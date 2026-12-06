use crate::{platform::Shared, presenter::Frame, terminal::Geometry};
use anyhow::Result;
use futures::channel::oneshot;
use gpui::{
    AnyWindowHandle, Bounds, Capslock, DevicePixels, DispatchEventResult, GpuSpecs, Modifiers,
    Pixels, PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow,
    Point, PromptButton, PromptLevel, RequestFrameOptions, Scene, Size, WindowAppearance,
    WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowVisibility, point, px, size,
};
use gpui_renderer_metal::{self as metal_renderer, MetalRenderer};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

type Callback<T> = RefCell<Option<T>>;

/// Calls a callback that may itself reach this window, so it can't stay borrowed meanwhile.
fn call<F: ?Sized, R>(slot: &Callback<Box<F>>, call: impl FnOnce(&mut F) -> R) -> Option<R> {
    let mut callback = slot.borrow_mut().take()?;
    let result = call(&mut callback);
    slot.borrow_mut().get_or_insert(callback);
    Some(result)
}

pub struct WindowState {
    pub handle: AnyWindowHandle,
    renderer: RefCell<MetalRenderer>,
    input_handler: RefCell<Option<PlatformInputHandler>>,
    request_frame: Callback<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Callback<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status_change: Callback<Box<dyn FnMut(bool)>>,
    resize: Callback<Box<dyn FnMut(Size<Pixels>, f32)>>,
    should_close: Callback<Box<dyn FnMut() -> bool>>,
    close: Cell<Option<Box<dyn FnOnce()>>>,
    title: RefCell<String>,
}

impl WindowState {
    pub fn new(handle: AnyWindowHandle) -> Result<Self> {
        Ok(Self {
            handle,
            renderer: RefCell::new(MetalRenderer::new_headless(
                metal_renderer::Context::default(),
            )?),
            input_handler: RefCell::default(),
            request_frame: RefCell::default(),
            input: RefCell::default(),
            active_status_change: RefCell::default(),
            resize: RefCell::default(),
            should_close: RefCell::default(),
            close: Cell::default(),
            title: RefCell::default(),
        })
    }

    pub fn request_frame(&self, options: RequestFrameOptions) {
        call(&self.request_frame, |callback| callback(options));
    }

    /// Returns whether the window used the event.
    pub fn dispatch(&self, event: PlatformInput) -> bool {
        call(&self.input, |callback| callback(event)).is_some_and(|result| !result.propagate)
    }

    pub fn set_active(&self, active: bool) {
        call(&self.active_status_change, |callback| callback(active));
    }

    pub fn resized(&self, size: Size<Pixels>, scale_factor: f32) {
        call(&self.resize, |callback| callback(size, scale_factor));
    }

    pub fn with_input_handler(&self, update: impl FnOnce(&mut PlatformInputHandler)) {
        let Some(mut handler) = self.input_handler.borrow_mut().take() else {
            return;
        };
        update(&mut handler);
        self.input_handler.borrow_mut().get_or_insert(handler);
    }
}

/// A window that fills the terminal. The one opened last is the one that shows.
pub struct TerminalWindow {
    state: Rc<WindowState>,
    shared: Rc<Shared>,
}

impl TerminalWindow {
    pub fn new(state: Rc<WindowState>, shared: Rc<Shared>) -> Self {
        Self { state, shared }
    }

    fn is_shown(&self) -> bool {
        self.shared
            .shown_window()
            .is_some_and(|shown| Rc::ptr_eq(&shown, &self.state))
    }

    fn geometry(&self) -> Geometry {
        self.shared.geometry.get()
    }
}

impl Drop for TerminalWindow {
    fn drop(&mut self) {
        self.shared.remove_window(&self.state);
        if let Some(close) = self.state.close.take() {
            close();
        }
    }
}

impl HasWindowHandle for TerminalWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        Err(HandleError::NotSupported)
    }
}

impl HasDisplayHandle for TerminalWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Err(HandleError::NotSupported)
    }
}

impl PlatformWindow for TerminalWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(0.)), self.content_size())
    }

    fn is_maximized(&self) -> bool {
        true
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.bounds())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.shared.content_size()
    }

    fn resize(&mut self, _size: Size<Pixels>) {}

    fn scale_factor(&self) -> f32 {
        self.shared.scale_factor
    }

    fn appearance(&self) -> WindowAppearance {
        self.shared.appearance()
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.shared.display()
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.shared.mouse_position.get()
    }

    fn modifiers(&self) -> Modifiers {
        self.shared.modifiers.get()
    }

    fn capslock(&self) -> Capslock {
        Capslock::default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        *self.state.input_handler.borrow_mut() = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.state.input_handler.borrow_mut().take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self) {
        self.shared.raise_window(&self.state);
    }

    fn is_active(&self) -> bool {
        self.shared.focused.get() && self.is_shown()
    }

    fn visibility(&self) -> WindowVisibility {
        WindowVisibility::Visible
    }

    fn is_hovered(&self) -> bool {
        self.is_active()
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Opaque
    }

    fn set_title(&mut self, title: &str) {
        *self.state.title.borrow_mut() = title.to_string();
    }

    fn get_title(&self) -> String {
        self.state.title.borrow().clone()
    }

    fn set_background_appearance(&self, _background_appearance: WindowBackgroundAppearance) {}

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {}

    // There are no window buttons to leave room for.
    fn is_fullscreen(&self) -> bool {
        true
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        *self.state.request_frame.borrow_mut() = Some(callback);
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        *self.state.input.borrow_mut() = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        *self.state.active_status_change.borrow_mut() = Some(callback);
    }

    fn on_visibility_change(&self, _callback: Box<dyn FnMut(WindowVisibility)>) {}

    fn on_hover_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        *self.state.resize.borrow_mut() = Some(callback);
    }

    fn on_moved(&self, _callback: Box<dyn FnMut()>) {}

    fn on_display_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        *self.state.should_close.borrow_mut() = Some(callback);
    }

    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.state.close.set(Some(callback));
    }

    fn on_appearance_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn draw(&self, scene: &Scene) {
        if !self.is_shown() {
            return;
        }
        let geometry = self.geometry();
        let started = Instant::now();
        let mut pixels = self.shared.presenter.take_buffer();
        let rendered = self.state.renderer.borrow_mut().render_scene_to_pixels(
            scene,
            size(
                DevicePixels(geometry.width() as i32),
                DevicePixels(geometry.height() as i32),
            ),
            &mut pixels,
        );
        match rendered {
            Ok(()) => self.shared.presenter.submit(Frame {
                pixels,
                geometry,
                render_time: started.elapsed(),
            }),
            Err(error) => log::error!("failed to render: {error:#}"),
        }
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.state.renderer.borrow().sprite_atlas().clone()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        self.shared.set_text_position(bounds);
    }
}
