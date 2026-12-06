use crate::{
    input::{InputParser, KeyPhase, MousePhase, TerminalInput},
    presenter::Presenter,
    terminal::{self, Geometry},
    window::{TerminalWindow, WindowState},
};
use anyhow::{Context as _, Result};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
};
use gpui::{
    Action, ActivityGuard, AnyWindowHandle, BackgroundExecutor, Bounds, Capslock, ClipboardItem,
    CursorStyle, ForegroundExecutor, KeyDownEvent, KeyUpEvent, Keymap, Menu, MenuItem, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    NavigationDirection, OwnedMenu, PathPromptOptions, Pixels, Platform, PlatformDisplay,
    PlatformInfo, PlatformInput, PlatformKeyboardLayout, PlatformKeyboardMapper,
    PlatformTextSystem, PlatformWindow, Point, PowerMode, RequestFrameOptions, ScrollDelta,
    ScrollEvent, Size, Task, ThermalState, WindowAppearance, WindowKind, WindowParams, point, px,
    size,
};
use gpui_platform_macos::MacPlatform;
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    fs::File,
    io::Write as _,
    mem,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// How often to check whether a window wants to draw.
const FRAME_INTERVAL: Duration = Duration::from_millis(8);
/// How often to check whether the terminal's size changed.
const RESIZE_INTERVAL_MS: i32 = 100;
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: Pixels = px(5.);

enum Event {
    Input(TerminalInput),
    Resized(Geometry),
    Closed,
}

impl Event {
    /// See [`TerminalInput::merge`].
    fn merge(&mut self, next: Event) -> Option<Event> {
        match (self, next) {
            (Event::Input(input), Event::Input(next)) => input.merge(next).map(Event::Input),
            (_, next) => Some(next),
        }
    }
}

struct Click {
    button: MouseButton,
    position: Point<Pixels>,
    time: Instant,
    count: usize,
}

pub struct Shared {
    mac: MacPlatform,
    pub presenter: Presenter,
    pub geometry: Cell<Geometry>,
    pub scale_factor: f32,
    pub focused: Cell<bool>,
    pub modifiers: Cell<Modifiers>,
    pub mouse_position: Cell<Point<Pixels>>,
    pressed_button: Cell<Option<MouseButton>>,
    last_click: RefCell<Option<Click>>,
    /// From back to front.
    windows: RefCell<Vec<Rc<WindowState>>>,
    /// The window that was last told it's active.
    active_window: RefCell<Weak<WindowState>>,
    had_window: Cell<bool>,
    quit: RefCell<Option<Box<dyn FnMut() -> bool>>>,
}

impl Shared {
    pub fn shown_window(&self) -> Option<Rc<WindowState>> {
        self.windows.borrow().last().cloned()
    }

    pub fn content_size(&self) -> Size<Pixels> {
        let geometry = self.geometry.get();
        size(
            px(geometry.width() as f32 / self.scale_factor),
            px(geometry.height() as f32 / self.scale_factor),
        )
    }

    pub fn appearance(&self) -> WindowAppearance {
        self.mac.window_appearance()
    }

    pub fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.mac.primary_display()
    }

    pub fn raise_window(&self, window: &Rc<WindowState>) {
        let mut windows = self.windows.borrow_mut();
        if let Some(index) = windows.iter().position(|other| Rc::ptr_eq(other, window)) {
            let window = windows.remove(index);
            windows.push(window);
        }
    }

    pub fn remove_window(&self, window: &Rc<WindowState>) {
        self.windows
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, window));
    }

    fn handle_event(&self, event: Event) {
        match event {
            Event::Closed => self.exit(),
            Event::Resized(geometry) => {
                self.geometry.set(geometry);
                let windows = self.windows.borrow().clone();
                for window in windows {
                    window.resized(self.content_size(), self.scale_factor);
                }
            }
            Event::Input(input) => {
                if let Some(window) = self.shown_window() {
                    self.handle_input(&window, input);
                }
            }
        }
    }

    /// Tells windows whether they're active, which changes as they cover each other and close.
    fn update_active_window(&self) {
        let shown = self.shown_window();
        let active = shown.clone().filter(|_| self.focused.get());
        let previous = self.active_window.replace(
            active
                .as_ref()
                .map_or_else(Weak::new, |window| Rc::downgrade(window)),
        );
        let previous = previous.upgrade();
        if previous.as_ref().map(Rc::as_ptr) == active.as_ref().map(Rc::as_ptr) {
            return;
        }
        if let Some(previous) = previous {
            previous.set_active(false);
        }
        if let Some(active) = active {
            active.set_active(true);
            active.request_frame(RequestFrameOptions {
                require_presentation: true,
                ..Default::default()
            });
        }
    }

    fn draw_if_idle(&self) {
        self.update_active_window();
        if self.had_window.get() && self.shown_window().is_none() {
            self.exit();
        }
        if self.presenter.is_idle()
            && let Some(window) = self.shown_window()
        {
            window.request_frame(RequestFrameOptions::default());
        }
    }

    /// Moves the terminal's hidden cursor, where it shows text that is still being composed.
    pub fn set_text_position(&self, bounds: Bounds<Pixels>) {
        let geometry = self.geometry.get();
        let cell = |position: Pixels, cell: u32, count: u32| {
            let cell = f32::from(position) * self.scale_factor / cell as f32;
            (cell.max(0.) as u32).min(count.saturating_sub(1))
        };
        self.presenter.set_cursor(
            cell(bounds.center().y, geometry.cell_height, geometry.rows),
            cell(bounds.left(), geometry.cell_width, geometry.columns),
        );
    }

    fn set_modifiers(&self, window: &WindowState, modifiers: Modifiers) {
        if self.modifiers.replace(modifiers) != modifiers {
            window.dispatch(PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                modifiers,
                capslock: Capslock::default(),
            }));
        }
    }

    fn handle_input(&self, window: &WindowState, input: TerminalInput) {
        match input {
            TerminalInput::ModifiersChanged(modifiers) => self.set_modifiers(window, modifiers),
            TerminalInput::Key {
                keystroke,
                phase,
                modifiers,
            } => {
                self.set_modifiers(window, modifiers);
                if phase == KeyPhase::Release {
                    window.dispatch(PlatformInput::KeyUp(KeyUpEvent { keystroke }));
                    return;
                }
                let text = keystroke
                    .key_char
                    .clone()
                    .filter(|text| !text.chars().any(char::is_control))
                    .filter(|_| !modifiers.control && !modifiers.platform);
                let handled = window.dispatch(PlatformInput::KeyDown(KeyDownEvent {
                    keystroke,
                    is_held: phase == KeyPhase::Repeat,
                    prefer_character_input: false,
                }));
                if !handled && let Some(text) = text {
                    window.with_input_handler(|handler| handler.replace_text_in_range(None, &text));
                }
            }
            TerminalInput::Text(text) => {
                window.with_input_handler(|handler| handler.replace_text_in_range(None, &text));
            }
            TerminalInput::Paste(text) => {
                window.with_input_handler(|handler| handler.paste(ClipboardItem::new_string(text)));
            }
            TerminalInput::Focus(focused) => {
                if self.focused.replace(focused) != focused && !focused {
                    self.set_modifiers(window, Modifiers::default());
                }
            }
            TerminalInput::Scroll {
                columns,
                rows,
                x,
                y,
                modifiers,
            } => {
                let geometry = self.geometry.get();
                let position = point(px(x / self.scale_factor), px(y / self.scale_factor));
                self.mouse_position.set(position);
                window.dispatch(PlatformInput::Scroll(ScrollEvent {
                    position,
                    delta: ScrollDelta::Pixels(point(
                        px(-columns as f32 * geometry.cell_width as f32 / self.scale_factor),
                        px(-rows as f32 * geometry.cell_height as f32 / self.scale_factor),
                    )),
                    modifiers: Modifiers {
                        platform: self.modifiers.get().platform,
                        ..modifiers
                    },
                    ..Default::default()
                }));
            }
            TerminalInput::Mouse {
                button,
                phase,
                x,
                y,
                modifiers,
            } => {
                let position = point(px(x / self.scale_factor), px(y / self.scale_factor));
                // Mouse reports have no bit for the command key.
                let modifiers = Modifiers {
                    platform: self.modifiers.get().platform,
                    ..modifiers
                };
                self.mouse_position.set(position);
                self.handle_mouse(window, button, phase, position, modifiers);
            }
            // The thread that reads the terminal passes these on itself.
            TerminalInput::GraphicsReply { .. } => {}
        }
    }

    fn handle_mouse(
        &self,
        window: &WindowState,
        button: u32,
        phase: MousePhase,
        position: Point<Pixels>,
        mut modifiers: Modifiers,
    ) {
        if phase == MousePhase::Move {
            window.dispatch(PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: self.pressed_button.get(),
                modifiers,
            }));
            return;
        }
        let mut button = match button {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            128 => MouseButton::Navigate(NavigationDirection::Back),
            129 => MouseButton::Navigate(NavigationDirection::Forward),
            _ => return,
        };
        // On a Mac, control-click is a right click.
        if button == MouseButton::Left
            && (self.pressed_button.get() == Some(MouseButton::Right)
                || (phase == MousePhase::Press && modifiers.control))
        {
            button = MouseButton::Right;
            modifiers.control = false;
        }

        if phase == MousePhase::Press {
            let mut last_click = self.last_click.borrow_mut();
            let now = Instant::now();
            let count = match &*last_click {
                Some(last)
                    if last.button == button
                        && now.duration_since(last.time) < DOUBLE_CLICK_INTERVAL
                        && (last.position.x - position.x).abs() < DOUBLE_CLICK_DISTANCE
                        && (last.position.y - position.y).abs() < DOUBLE_CLICK_DISTANCE =>
                {
                    last.count + 1
                }
                _ => 1,
            };
            *last_click = Some(Click {
                button,
                position,
                time: now,
                count,
            });
            drop(last_click);
            self.pressed_button.set(Some(button));
            window.dispatch(PlatformInput::MouseDown(MouseDownEvent {
                button,
                position,
                modifiers,
                click_count: count,
                first_mouse: false,
            }));
        } else {
            self.pressed_button.set(None);
            let click_count = self
                .last_click
                .borrow()
                .as_ref()
                .map_or(1, |click| click.count);
            window.dispatch(PlatformInput::MouseUp(MouseUpEvent {
                button,
                position,
                modifiers,
                click_count,
            }));
        }
    }

    fn exit(&self) -> ! {
        let quit = self.quit.borrow_mut().take();
        if let Some(mut quit) = quit {
            quit();
        }
        terminal::leave();
        std::process::exit(0);
    }
}

/// Shows an application's windows in the terminal it was started from.
pub struct TerminalPlatform(Rc<Shared>);

impl TerminalPlatform {
    /// Must be called on the main thread. The terminal isn't touched until the application runs.
    pub fn new() -> Result<Self> {
        let geometry = Geometry::query()?;
        let scale_factor = std::env::var("GPUI_TERMINAL_SCALE")
            .ok()
            .and_then(|scale| scale.parse().ok())
            .filter(|scale| *scale > 0.)
            .unwrap_or(2.);
        Ok(Self(Rc::new(Shared {
            mac: MacPlatform::new(true),
            presenter: Presenter::new()?,
            geometry: Cell::new(geometry),
            scale_factor,
            focused: Cell::new(true),
            modifiers: Cell::default(),
            mouse_position: Cell::default(),
            pressed_button: Cell::default(),
            last_click: RefCell::default(),
            windows: RefCell::default(),
            active_window: RefCell::default(),
            had_window: Cell::default(),
            quit: RefCell::default(),
        })))
    }

    fn start(&self) -> Result<()> {
        terminal::enter()?;
        let (sender, mut events) = mpsc::unbounded();
        let presenter = self.0.presenter.clone();
        let mut geometry = self.0.geometry.get();
        // Everything typed ends up in this file, so it's only for finding out what a terminal sends.
        let mut input_log = std::env::var_os("GPUI_TERMINAL_INPUT_LOG")
            .map(File::create)
            .transpose()
            .context("creating the input log")?;
        thread::Builder::new()
            .name("TerminalInput".into())
            .spawn(move || {
                let mut parser = InputParser::default();
                let mut buffer = [0; 16 * 1024];
                let mut last_resize_check = Instant::now();
                loop {
                    let Some(count) = terminal::read(&mut buffer, RESIZE_INTERVAL_MS) else {
                        sender.unbounded_send(Event::Closed).ok();
                        return;
                    };
                    if count > 0
                        && let Some(log) = &mut input_log
                        && let Err(error) = writeln!(log, "{}", buffer[..count].escape_ascii())
                    {
                        log::error!("logging input: {error}");
                        input_log = None;
                    }
                    for input in parser.push(&buffer[..count]) {
                        if let TerminalInput::GraphicsReply { ok, message } = &input {
                            if !ok {
                                log::error!("the terminal refused an image: {message}");
                            }
                            presenter.handle_reply(*ok);
                        } else if sender.unbounded_send(Event::Input(input)).is_err() {
                            return;
                        }
                    }
                    if last_resize_check.elapsed().as_millis() >= RESIZE_INTERVAL_MS as u128 {
                        last_resize_check = Instant::now();
                        if let Ok(current) = Geometry::query()
                            && current != geometry
                        {
                            geometry = current;
                            sender.unbounded_send(Event::Resized(current)).ok();
                        }
                    }
                }
            })
            .context("starting the input thread")?;

        let executor = self.0.mac.foreground_executor();
        let shared = self.0.clone();
        executor
            .spawn(async move {
                // Drawing takes longer than the time between two wheel reports. Drawing after each
                // of them would leave the rest waiting, and keep scrolling long after the user
                // stopped.
                let mut next = events.next().await;
                while let Some(mut event) = next.take() {
                    loop {
                        match events.next().now_or_never().flatten() {
                            Some(following) => {
                                if let Some(following) = event.merge(following) {
                                    shared.handle_event(mem::replace(&mut event, following));
                                }
                            }
                            None => break,
                        }
                    }
                    shared.handle_event(event);
                    shared.draw_if_idle();
                    next = events.next().await;
                }
            })
            .detach();

        let shared = self.0.clone();
        let timers = self.0.mac.background_executor();
        executor
            .spawn(async move {
                loop {
                    timers.timer(FRAME_INTERVAL).await;
                    shared.draw_if_idle();
                }
            })
            .detach();
        Ok(())
    }
}

impl Platform for TerminalPlatform {
    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        if let Err(error) = self.start() {
            terminal::leave();
            eprintln!("cannot show the application in this terminal: {error:#}");
            std::process::exit(1);
        }
        self.0.mac.run(on_finish_launching);
    }

    fn quit(&self) {
        // Quitting calls back into the application, which is usually borrowed right now.
        let shared = self.0.clone();
        self.0
            .mac
            .foreground_executor()
            .spawn(async move { shared.exit() })
            .detach();
    }

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        *self.0.quit.borrow_mut() = Some(callback);
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        self.0.shown_window().map(|window| window.handle)
    }

    fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        Some(
            self.0
                .windows
                .borrow()
                .iter()
                .rev()
                .map(|window| window.handle)
                .collect(),
        )
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        // Every window fills the terminal, which isn't what a popup is for.
        anyhow::ensure!(
            !matches!(
                options.kind,
                WindowKind::PopUp | WindowKind::AnchoredPopup(_)
            ),
            "popup windows aren't supported in a terminal"
        );
        let state = Rc::new(WindowState::new(handle)?);
        self.0.windows.borrow_mut().push(state.clone());
        self.0.had_window.set(true);
        Ok(Box::new(TerminalWindow::new(state, self.0.clone())))
    }

    fn restart(&self, _binary_path: Option<PathBuf>, _arguments: Vec<OsString>) {
        log::error!("an application in a terminal can't restart itself");
    }

    fn activate(&self, _ignoring_other_apps: bool) {}

    fn hide(&self) {}

    fn hide_other_apps(&self) {}

    fn unhide_other_apps(&self) {}

    fn set_menus(&self, _menus: Vec<Menu>, _keymap: &Keymap) {}

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        None
    }

    fn set_dock_menu(&self, _menu: Vec<MenuItem>, _keymap: &Keymap) {}

    fn on_app_menu_action(&self, _callback: Box<dyn FnMut(&dyn Action)>) {}

    fn on_will_open_app_menu(&self, _callback: Box<dyn FnMut()>) {}

    fn on_validate_app_menu_command(&self, _callback: Box<dyn FnMut(&dyn Action) -> bool>) {}

    fn set_cursor_style(&self, _style: CursorStyle) {}

    fn hide_cursor_until_mouse_moves(&self) {}

    fn is_cursor_visible(&self) -> bool {
        true
    }

    fn platform_info(&self) -> PlatformInfo {
        self.0.mac.platform_info()
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.0.mac.background_executor()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.0.mac.foreground_executor()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.0.mac.text_system()
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        self.0.mac.displays()
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.0.mac.primary_display()
    }

    fn on_displays_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn window_appearance(&self) -> WindowAppearance {
        self.0.appearance()
    }

    fn open_url(&self, url: &str) {
        self.0.mac.open_url(url)
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.0.mac.on_open_urls(callback)
    }

    fn register_url_scheme(&self, url: &str) -> Task<Result<()>> {
        self.0.mac.register_url_scheme(url)
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        self.0.mac.prompt_for_paths(options)
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        self.0.mac.prompt_for_new_path(directory, suggested_name)
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        self.0.mac.can_select_mixed_files_and_dirs()
    }

    fn reveal_path(&self, path: &Path) {
        self.0.mac.reveal_path(path)
    }

    fn open_with_system(&self, path: &Path) {
        self.0.mac.open_with_system(path)
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        self.0.mac.on_reopen(callback)
    }

    fn on_system_sleep(&self, _callback: Box<dyn FnMut()>) {}

    fn on_system_wake(&self, _callback: Box<dyn FnMut()>) {}

    fn thermal_state(&self) -> ThermalState {
        self.0.mac.thermal_state()
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        self.0.mac.on_thermal_state_change(callback)
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        self.0.mac.prevent_idle_sleep(reason)
    }

    fn power_mode(&self) -> PowerMode {
        self.0.mac.power_mode()
    }

    fn app_path(&self) -> Result<PathBuf> {
        self.0.mac.app_path()
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        self.0.mac.path_for_auxiliary_executable(name)
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        self.0.mac.should_auto_hide_scrollbars()
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        self.0.mac.read_from_clipboard()
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        self.0.mac.write_to_clipboard(item)
    }

    fn read_from_find_pasteboard(&self) -> Option<ClipboardItem> {
        self.0.mac.read_from_find_pasteboard()
    }

    fn write_to_find_pasteboard(&self, item: ClipboardItem) {
        self.0.mac.write_to_find_pasteboard(item)
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        self.0.mac.write_credentials(url, username, password)
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        self.0.mac.read_credentials(url)
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        self.0.mac.delete_credentials(url)
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        self.0.mac.keyboard_layout()
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        self.0.mac.keyboard_mapper()
    }

    fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
        self.0.mac.on_keyboard_layout_change(callback)
    }
}
