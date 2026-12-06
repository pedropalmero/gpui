use anyhow::{Context as _, Result};
use parking_lot::Mutex;
use std::{
    io::{self, Write as _},
    mem::MaybeUninit,
    sync::Once,
};

const ENTER: &[u8] = b"\x1b[?1049h\x1b[2J\x1b[?25l\x1b[>31u\
    \x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1004h\x1b[?2004h";
const LEAVE: &[u8] = b"\x1b[?2026l\x1b_Ga=d,d=A,q=2\x1b\\\
    \x1b[?2004l\x1b[?1004l\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[<u\x1b[?25h\x1b[?1049l";

static ORIGINAL_MODE: Mutex<Option<libc::termios>> = Mutex::new(None);

/// The terminal's size, with cells measured in device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub columns: u32,
    pub rows: u32,
    pub cell_width: u32,
    pub cell_height: u32,
}

impl Geometry {
    pub fn query() -> Result<Self> {
        let mut size = MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: TIOCGWINSZ fills in the `winsize` it is given.
        let size = unsafe {
            if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error()).context("reading the terminal's size");
            }
            size.assume_init()
        };
        let geometry = Self {
            columns: size.ws_col as u32,
            rows: size.ws_row as u32,
            cell_width: (size.ws_xpixel as u32)
                .checked_div(size.ws_col as u32)
                .unwrap_or(0),
            cell_height: (size.ws_ypixel as u32)
                .checked_div(size.ws_row as u32)
                .unwrap_or(0),
        };
        anyhow::ensure!(
            geometry.cell_width > 0 && geometry.cell_height > 0,
            "the terminal doesn't report its size in pixels"
        );
        Ok(geometry)
    }

    pub fn width(&self) -> u32 {
        self.columns * self.cell_width
    }

    pub fn height(&self) -> u32 {
        self.rows * self.cell_height
    }
}

pub fn write(bytes: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

/// Takes over the terminal until [`leave`].
pub fn enter() -> Result<()> {
    let mut mode = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `tcgetattr` fills in the `termios` it is given when it returns 0.
    let original = unsafe {
        if libc::tcgetattr(libc::STDIN_FILENO, mode.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error()).context("standard input is not a terminal");
        }
        mode.assume_init()
    };
    let mut raw = original;
    // SAFETY: `raw` is an initialized `termios`.
    unsafe {
        libc::cfmakeraw(&mut raw);
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
            return Err(io::Error::last_os_error()).context("switching the terminal to raw mode");
        }
    }
    *ORIGINAL_MODE.lock() = Some(original);

    static PANIC_HOOK: Once = Once::new();
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            leave();
            previous(info);
        }));
    });

    // Closing the terminal ends the input, and that quits the application properly.
    extern "C" fn ignore_hangup(_: libc::c_int) {}
    // SAFETY: The handler does nothing. Unlike SIG_IGN, child processes don't inherit it.
    unsafe {
        libc::signal(
            libc::SIGHUP,
            ignore_hangup as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }

    write(ENTER).context("writing to the terminal")
}

pub fn leave() {
    let Some(original) = ORIGINAL_MODE.lock().take() else {
        return;
    };
    if let Err(error) = write(LEAVE) {
        log::error!("restoring the terminal: {error}");
    }
    // SAFETY: `original` came from `tcgetattr`.
    unsafe {
        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &original);
    }
}

/// Waits up to `timeout_ms` for input. Returns `None` at the end of input.
pub fn read(buffer: &mut [u8], timeout_ms: i32) -> Option<usize> {
    let mut descriptor = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `descriptor` is one valid pollfd, and `read` stays within `buffer`.
    unsafe {
        if libc::poll(&mut descriptor, 1, timeout_ms) <= 0 {
            return Some(0);
        }
        match libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) {
            count if count > 0 => Some(count as usize),
            0 => None,
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => Some(0),
            _ => None,
        }
    }
}
