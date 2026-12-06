use crate::terminal::{self, Geometry};
use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use flate2::{Compression, write::ZlibEncoder};
use parking_lot::{Condvar, Mutex};
use rayon::prelude::*;
use std::{
    ffi::CString,
    fmt::Write as _,
    io::{self, Write as _},
    mem,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// The size tiles aim for, in device pixels. Only tiles that changed are sent.
const TILE_WIDTH: u32 = 512;
const TILE_HEIGHT: u32 = 256;
/// How long to wait for the terminal to take a frame before sending the next one regardless.
const REPLY_TIMEOUT: Duration = Duration::from_millis(500);

/// A rendered frame, as tightly packed BGRA rows.
pub struct Frame {
    pub pixels: Vec<u8>,
    pub geometry: Geometry,
    pub render_time: Duration,
}

/// What it took to show a frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameStats {
    /// How many frames have been shown.
    pub count: usize,
    pub render_time: Duration,
    /// Finding what changed and copying it to shared memory.
    pub encode_time: Duration,
    /// From writing the frame until the terminal replied that it has it.
    pub terminal_time: Duration,
    pub tiles_sent: usize,
    pub tiles: usize,
    pub bytes_sent: usize,
    pub timed_out: bool,
}

static STATS: Mutex<Vec<FrameStats>> = Mutex::new(Vec::new());

/// The frames shown so far, oldest first.
pub fn frame_stats() -> Vec<FrameStats> {
    STATS.lock().clone()
}

#[derive(Default)]
struct Mailbox {
    frame: Option<Frame>,
    recycled: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    submitted: Condvar,
    redraw_all: AtomicBool,
    /// The row and column to leave the terminal's cursor at.
    cursor: Mutex<(u32, u32)>,
}

/// Shows frames in the terminal, from a thread of its own.
#[derive(Clone)]
pub struct Presenter {
    shared: Arc<Shared>,
    replies: mpsc::Sender<bool>,
}

impl Presenter {
    pub fn new() -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let (replies, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("TerminalPresenter".into())
            .spawn({
                let shared = shared.clone();
                move || run(&shared, &receiver)
            })
            .context("starting the presenter thread")?;
        Ok(Self { shared, replies })
    }

    /// Whether no frame is waiting. The next one can be rendered while the last is being sent.
    pub fn is_idle(&self) -> bool {
        self.shared.mailbox.lock().frame.is_none()
    }

    pub fn take_buffer(&self) -> Vec<u8> {
        self.shared
            .mailbox
            .lock()
            .recycled
            .pop()
            .unwrap_or_default()
    }

    /// Shows a frame, in place of any that is still waiting.
    pub fn submit(&self, frame: Frame) {
        let mut mailbox = self.shared.mailbox.lock();
        if let Some(skipped) = mailbox.frame.replace(frame) {
            mailbox.recycled.push(skipped.pixels);
        }
        self.shared.submitted.notify_one();
    }

    /// Leaves the terminal's cursor at a cell, from now on.
    pub fn set_cursor(&self, row: u32, column: u32) {
        let mut cursor = self.shared.cursor.lock();
        if mem::replace(&mut *cursor, (row, column)) != (row, column)
            && let Err(error) = terminal::write(move_cursor(*cursor).as_bytes())
        {
            log::error!("moving the cursor: {error}");
        }
    }

    pub fn handle_reply(&self, ok: bool) {
        // The presenter thread runs until the process exits.
        self.replies.send(ok).ok();
    }
}

fn move_cursor((row, column): (u32, u32)) -> String {
    format!("\x1b[{};{}H", row + 1, column + 1)
}

fn run(shared: &Shared, replies: &mpsc::Receiver<bool>) {
    let mut previous: Option<Frame> = None;
    loop {
        let frame = {
            let mut mailbox = shared.mailbox.lock();
            loop {
                if let Some(frame) = mailbox.frame.take() {
                    break frame;
                }
                shared.submitted.wait(&mut mailbox);
            }
        };
        let redraw_all = shared.redraw_all.swap(false, Ordering::AcqRel);
        let base = previous
            .as_ref()
            .filter(|previous| !redraw_all && previous.geometry == frame.geometry);
        match present(&frame, base, &shared.cursor, replies) {
            Ok(mut stats) => {
                let mut all = STATS.lock();
                stats.count = all.len() + 1;
                if stats.tiles_sent > 0 {
                    all.push(stats);
                }
                if stats.timed_out {
                    log::warn!("the terminal didn't reply to a frame: {stats:?}");
                }
            }
            Err(error) => {
                log::error!("showing a frame: {error:#}");
                shared.redraw_all.store(true, Ordering::Release);
            }
        }
        if let Some(previous) = previous.replace(frame) {
            shared.mailbox.lock().recycled.push(previous.pixels);
        }
    }
}

/// Part of a frame that covers whole cells, as one image.
struct Tile {
    id: u32,
    column: u32,
    row: u32,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

fn tiles(geometry: Geometry) -> Vec<Tile> {
    let columns_per_tile = TILE_WIDTH.div_ceil(geometry.cell_width);
    let rows_per_tile = TILE_HEIGHT.div_ceil(geometry.cell_height);
    let mut tiles = Vec::new();
    for row in (0..geometry.rows).step_by(rows_per_tile as usize) {
        for column in (0..geometry.columns).step_by(columns_per_tile as usize) {
            tiles.push(Tile {
                id: tiles.len() as u32 + 1,
                column,
                row,
                x: (column * geometry.cell_width) as usize,
                y: (row * geometry.cell_height) as usize,
                width: (columns_per_tile.min(geometry.columns - column) * geometry.cell_width)
                    as usize,
                height: (rows_per_tile.min(geometry.rows - row) * geometry.cell_height) as usize,
            });
        }
    }
    tiles
}

impl Tile {
    fn rows<'a>(&self, pixels: &'a [u8], geometry: Geometry) -> impl Iterator<Item = &'a [u8]> {
        let stride = geometry.width() as usize * 4;
        let (x, width) = (self.x * 4, self.width * 4);
        pixels
            .chunks_exact(stride)
            .skip(self.y)
            .take(self.height)
            .map(move |row| &row[x..x + width])
    }
}

fn present(
    frame: &Frame,
    base: Option<&Frame>,
    cursor: &Mutex<(u32, u32)>,
    replies: &mpsc::Receiver<bool>,
) -> Result<FrameStats> {
    let started = Instant::now();
    let tiles = tiles(frame.geometry);
    let changed = tiles
        .par_iter()
        .filter(|tile| {
            base.is_none_or(|base| {
                tile.rows(&frame.pixels, frame.geometry)
                    .ne(tile.rows(&base.pixels, base.geometry))
            })
        })
        .map(|tile| Ok((tile, SharedMemory::new(&compress(tile, frame)?)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut stats = FrameStats {
        render_time: frame.render_time,
        tiles: tiles.len(),
        tiles_sent: changed.len(),
        ..Default::default()
    };
    if changed.is_empty() {
        return Ok(stats);
    }

    let mut output = String::from("\x1b[?2026h");
    if base.is_none() {
        output.push_str("\x1b_Ga=d,d=A,q=2\x1b\\");
    }
    for (index, (tile, memory)) in changed.iter().enumerate() {
        // Only the last tile asks for a reply, which says that the terminal has the whole frame.
        let quiet = if index + 1 == changed.len() { 0 } else { 2 };
        // Shared memory is as long as whole pages, so the terminal has to be told where to stop.
        write!(
            output,
            "\x1b[{};{}H\x1b_Ga=T,q={quiet},i={},p=1,C=1,f=24,o=z,t=s,s={},v={},S={};{}\x1b\\",
            tile.row + 1,
            tile.column + 1,
            tile.id,
            tile.width,
            tile.height,
            memory.length,
            BASE64.encode(memory.name.as_bytes()),
        )?;
    }
    stats.bytes_sent = changed.iter().map(|(_, memory)| memory.length).sum();
    stats.encode_time = started.elapsed();

    while replies.try_recv().is_ok() {}
    let written = Instant::now();
    // The cursor stays locked so that it can't move in the middle of the frame.
    let cursor = cursor.lock();
    output.push_str(&move_cursor(*cursor));
    output.push_str("\x1b[?2026l");
    terminal::write(output.as_bytes()).context("writing a frame to the terminal")?;
    drop(cursor);
    let reply = replies.recv_timeout(REPLY_TIMEOUT);
    stats.terminal_time = written.elapsed();
    stats.timed_out = reply.is_err();
    Ok(stats)
}

fn compress(tile: &Tile, frame: &Frame) -> Result<Vec<u8>> {
    let mut rgb = Vec::with_capacity(tile.width * tile.height * 3);
    for row in tile.rows(&frame.pixels, frame.geometry) {
        for pixel in row.chunks_exact(4) {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
    }
    // Sending pixels uncompressed takes the Rex server about nine times as long.
    let mut encoder = ZlibEncoder::new(Vec::with_capacity(rgb.len() / 8), Compression::fast());
    encoder.write_all(&rgb)?;
    Ok(encoder.finish()?)
}

/// Shared memory for the terminal to read. It normally removes it then, and dropping this removes
/// it if it didn't.
struct SharedMemory {
    name: CString,
    length: usize,
}

impl SharedMemory {
    fn new(contents: &[u8]) -> Result<Self> {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let name = CString::new(format!("/gpui{}-{id}", std::process::id()))?;
        let length = contents.len();
        // SAFETY: `name` is a C string.
        let descriptor = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::c_uint,
            )
        };
        if descriptor < 0 {
            return Err(io::Error::last_os_error()).context("creating shared memory");
        }
        let memory = Self { name, length };
        // SAFETY: The descriptor was just opened, and nothing else owns it.
        let descriptor = unsafe { OwnedFd::from_raw_fd(descriptor) };
        // SAFETY: The mapping is as long as `contents`, and is unmapped before returning.
        unsafe {
            if libc::ftruncate(descriptor.as_raw_fd(), length as libc::off_t) != 0 {
                return Err(io::Error::last_os_error()).context("sizing shared memory");
            }
            let address = libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                descriptor.as_raw_fd(),
                0,
            );
            if address == libc::MAP_FAILED {
                return Err(io::Error::last_os_error()).context("mapping shared memory");
            }
            ptr::copy_nonoverlapping(contents.as_ptr(), address.cast(), length);
            libc::munmap(address, length);
        }
        Ok(memory)
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        // SAFETY: `name` is a C string.
        unsafe { libc::shm_unlink(self.name.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_cover_the_terminal_exactly_once() {
        let geometry = Geometry {
            columns: 101,
            rows: 37,
            cell_width: 17,
            cell_height: 35,
        };
        let mut covered = vec![0u8; (geometry.width() * geometry.height()) as usize];
        for tile in tiles(geometry) {
            assert_eq!(tile.x as u32, tile.column * geometry.cell_width);
            assert_eq!(tile.y as u32, tile.row * geometry.cell_height);
            for y in tile.y..tile.y + tile.height {
                for x in tile.x..tile.x + tile.width {
                    covered[y * geometry.width() as usize + x] += 1;
                }
            }
        }
        assert!(covered.iter().all(|count| *count == 1));
    }
}
