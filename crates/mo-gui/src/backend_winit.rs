use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use softbuffer::{Context, Surface};
use tiny_skia::Pixmap;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};
use winit::window::{CursorIcon, Window, WindowAttributes, WindowId};

use crate::protocol::{
    CursorKind, GuiError, GuiEvent, KeyModifiers, MAX_WINDOW_DIM, MenuSpec, MouseButton,
    decode_draw_stream, encode_gui_event, match_menu_shortcut,
};
use crate::renderer::Renderer;

const MAX_EVENTS_BATCH: usize = 256;

struct RealWindowEntry {
    winit_window: Arc<Window>,
    surface: Surface<Arc<Window>, Arc<Window>>,
    logical_width: u32,
    logical_height: u32,
    scale_factor: f32,
    cursor_x: f32,
    cursor_y: f32,
    modifiers: KeyModifiers,
    menus: Vec<MenuSpec>,
    pending_events: VecDeque<Vec<u8>>,
}

struct PendingOpen {
    title: String,
    width: u32,
    height: u32,
    min_width: u32,
    min_height: u32,
    resizable: bool,
    result: Option<Result<WindowId, GuiError>>,
}

struct WinitAppState {
    pending_open: Option<PendingOpen>,
    windows: HashMap<WindowId, RealWindowEntry>,
}

impl ApplicationHandler for WinitAppState {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.try_fulfill_pending_open(event_loop);
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(entry) = self.windows.get_mut(&window_id) else {
            return;
        };
        match &event {
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                entry.scale_factor = (*scale_factor as f32).max(0.5);
                let size = entry.winit_window.inner_size();
                entry.logical_width =
                    ((size.width as f32) / entry.scale_factor).round().max(1.0) as u32;
                entry.logical_height =
                    ((size.height as f32) / entry.scale_factor).round().max(1.0) as u32;
                push_window_event(
                    entry,
                    &GuiEvent::Resized {
                        width: entry.logical_width,
                        height: entry.logical_height,
                        scale: entry.scale_factor,
                    },
                );
                return;
            }
            WindowEvent::Resized(phys) => {
                let sf = (entry.winit_window.scale_factor() as f32).max(0.5);
                entry.scale_factor = sf;
                entry.logical_width = ((phys.width as f32) / sf).round().max(1.0) as u32;
                entry.logical_height = ((phys.height as f32) / sf).round().max(1.0) as u32;
                push_window_event(
                    entry,
                    &GuiEvent::Resized {
                        width: entry.logical_width,
                        height: entry.logical_height,
                        scale: sf,
                    },
                );
                return;
            }
            WindowEvent::ModifiersChanged(mods) => {
                let st = mods.state();
                entry.modifiers = KeyModifiers {
                    shift: st.shift_key(),
                    ctrl: st.control_key(),
                    alt: st.alt_key(),
                    meta: st.super_key(),
                };
                return;
            }
            _ => {}
        }

        for ev in translate_window_event(
            &event,
            entry.scale_factor,
            entry.modifiers,
            &mut entry.cursor_x,
            &mut entry.cursor_y,
            &entry.menus,
        ) {
            push_window_event(entry, &ev);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.try_fulfill_pending_open(event_loop);
    }
}

impl WinitAppState {
    fn try_fulfill_pending_open(&mut self, event_loop: &ActiveEventLoop) {
        let Some(ref mut req) = self.pending_open else {
            return;
        };
        if req.result.is_some() {
            return;
        }
        let mut attrs = WindowAttributes::default()
            .with_title(req.title.clone())
            .with_inner_size(LogicalSize::new(req.width as f64, req.height as f64))
            .with_resizable(req.resizable);
        if req.min_width > 0 && req.min_height > 0 {
            attrs = attrs.with_min_inner_size(LogicalSize::new(
                req.min_width as f64,
                req.min_height as f64,
            ));
        }
        match event_loop.create_window(attrs) {
            Ok(raw_win) => {
                let winit_window = Arc::new(raw_win);
                let id = winit_window.id();
                let sf = (winit_window.scale_factor() as f32).max(0.5);
                let phys: PhysicalSize<u32> = winit_window.inner_size();
                let logical_w = ((phys.width as f32) / sf).round().max(1.0) as u32;
                let logical_h = ((phys.height as f32) / sf).round().max(1.0) as u32;
                let ctx = match Context::new(Arc::clone(&winit_window)) {
                    Ok(c) => c,
                    Err(e) => {
                        req.result = Some(Err(GuiError::WindowFailed(format!(
                            "softbuffer context failed: {e}"
                        ))));
                        return;
                    }
                };
                let surface = match Surface::new(&ctx, Arc::clone(&winit_window)) {
                    Ok(s) => s,
                    Err(e) => {
                        req.result = Some(Err(GuiError::WindowFailed(format!(
                            "softbuffer surface failed: {e}"
                        ))));
                        return;
                    }
                };
                self.windows.insert(
                    id,
                    RealWindowEntry {
                        winit_window,
                        surface,
                        logical_width: logical_w.max(req.width),
                        logical_height: logical_h.max(req.height),
                        scale_factor: sf,
                        cursor_x: 0.0,
                        cursor_y: 0.0,
                        modifiers: KeyModifiers::default(),
                        menus: Vec::new(),
                        pending_events: VecDeque::new(),
                    },
                );
                req.result = Some(Ok(id));
            }
            Err(e) => {
                req.result = Some(Err(GuiError::WindowFailed(format!(
                    "create_window failed: {e}"
                ))));
            }
        }
    }
}

/// Real OS window backend driven synchronously via `winit::platform::pump_events` + `softbuffer`.
pub struct RealGuiBackend {
    event_loop: Option<EventLoop<()>>,
    app: WinitAppState,
    renderer: Renderer,
    last_pixmaps: HashMap<WindowId, Pixmap>,
}

impl Default for RealGuiBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl RealGuiBackend {
    /// Creates an uninitialized backend (defers OS `EventLoop` creation until the first window opens).
    #[must_use]
    pub fn new() -> Self {
        Self {
            event_loop: None,
            app: WinitAppState {
                pending_open: None,
                windows: HashMap::new(),
            },
            renderer: Renderer::new(),
            last_pixmaps: HashMap::new(),
        }
    }

    fn ensure_event_loop(&mut self) -> Result<(), GuiError> {
        if self.event_loop.is_none() {
            let el = EventLoop::new().map_err(|e| {
                GuiError::WindowFailed(format!("failed to create OS event loop: {e}"))
            })?;
            self.event_loop = Some(el);
        }
        Ok(())
    }

    /// Opens a native OS window and returns its internal `WindowId`.
    pub fn open_window(
        &mut self,
        title: String,
        width: i64,
        height: i64,
        min_width: i64,
        min_height: i64,
        resizable: bool,
    ) -> Result<WindowId, GuiError> {
        let w = u32::try_from(width)
            .ok()
            .filter(|&v| v > 0 && v <= MAX_WINDOW_DIM)
            .ok_or_else(|| GuiError::WindowFailed(format!("invalid window width {width}")))?;
        let h = u32::try_from(height)
            .ok()
            .filter(|&v| v > 0 && v <= MAX_WINDOW_DIM)
            .ok_or_else(|| GuiError::WindowFailed(format!("invalid window height {height}")))?;
        let min_w = u32::try_from(min_width.clamp(0, i64::from(MAX_WINDOW_DIM))).unwrap_or(0);
        let min_h = u32::try_from(min_height.clamp(0, i64::from(MAX_WINDOW_DIM))).unwrap_or(0);

        self.ensure_event_loop()?;
        self.app.pending_open = Some(PendingOpen {
            title,
            width: w,
            height: h,
            min_width: min_w,
            min_height: min_h,
            resizable,
            result: None,
        });

        let Some(ref mut el) = self.event_loop else {
            return Err(GuiError::WindowFailed("event loop missing".to_string()));
        };
        for _ in 0..16 {
            let status = el.pump_app_events(Some(Duration::from_millis(2)), &mut self.app);
            if let Some(ref req) = self.app.pending_open
                && req.result.is_some()
            {
                break;
            }
            if matches!(status, PumpStatus::Exit(_)) {
                break;
            }
        }
        let Some(pending) = self.app.pending_open.take() else {
            return Err(GuiError::WindowFailed(
                "window request state lost".to_string(),
            ));
        };
        pending.result.unwrap_or_else(|| {
            Err(GuiError::WindowFailed(
                "window creation did not complete on event loop resume".to_string(),
            ))
        })
    }

    /// Presents a `MODR` v1 draw stream onto the native window surface.
    pub fn present(&mut self, id: WindowId, stream: &[u8]) -> Result<(), GuiError> {
        let (lw, lh, sf) = {
            let entry = self.app.windows.get(&id).ok_or(GuiError::Closed)?;
            (
                entry.logical_width,
                entry.logical_height,
                entry.scale_factor,
            )
        };
        let cmds = decode_draw_stream(stream)?;
        let pixmap = self.renderer.render_frame(lw, lh, sf, &cmds)?;
        let pw = pixmap.width();
        let ph = pixmap.height();
        let (Some(nz_w), Some(nz_h)) = (NonZeroU32::new(pw), NonZeroU32::new(ph)) else {
            return Err(GuiError::RenderFailed("zero-sized pixmap".to_string()));
        };

        {
            let entry = self.app.windows.get_mut(&id).ok_or(GuiError::Closed)?;
            entry
                .surface
                .resize(nz_w, nz_h)
                .map_err(|e| GuiError::RenderFailed(format!("surface resize failed: {e}")))?;
            let mut buffer = entry
                .surface
                .buffer_mut()
                .map_err(|e| GuiError::RenderFailed(format!("surface buffer failed: {e}")))?;
            let src = pixmap.pixels();
            let count = buffer.len().min(src.len());
            for (dst_px, src_px) in buffer[..count].iter_mut().zip(&src[..count]) {
                // `tiny-skia` pixmaps are premultiplied; unpremultiply or pack directly if opaque.
                let r = u32::from(src_px.red());
                let g = u32::from(src_px.green());
                let b = u32::from(src_px.blue());
                *dst_px = (r << 16) | (g << 8) | b;
            }
            buffer
                .present()
                .map_err(|e| GuiError::RenderFailed(format!("surface present failed: {e}")))?;
        }
        self.last_pixmaps.insert(id, pixmap);
        Ok(())
    }

    /// Pumps the native OS event loop up to `timeout` and drains queued events for `id`.
    pub fn poll_events(
        &mut self,
        id: WindowId,
        timeout: Duration,
    ) -> Result<Vec<Vec<u8>>, GuiError> {
        if !self.app.windows.contains_key(&id) {
            return Err(GuiError::Closed);
        }
        if let Some(ref mut el) = self.event_loop {
            let capped = timeout.min(Duration::from_millis(50));
            let _ = el.pump_app_events(Some(capped), &mut self.app);
        }
        let entry = self.app.windows.get_mut(&id).ok_or(GuiError::Closed)?;
        let n = entry.pending_events.len().min(MAX_EVENTS_BATCH);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            if let Some(ev) = entry.pending_events.pop_front() {
                out.push(ev);
            }
        }
        Ok(out)
    }

    #[must_use]
    pub fn size(&self, id: WindowId) -> (u32, u32) {
        self.app
            .windows
            .get(&id)
            .map_or((0, 0), |e| (e.logical_width, e.logical_height))
    }

    #[must_use]
    pub fn scale_factor(&self, id: WindowId) -> f32 {
        self.app.windows.get(&id).map_or(1.0, |e| e.scale_factor)
    }

    pub fn set_title(&self, id: WindowId, title: &str) -> Result<(), GuiError> {
        let entry = self.app.windows.get(&id).ok_or(GuiError::Closed)?;
        entry.winit_window.set_title(title);
        Ok(())
    }

    pub fn set_cursor(&self, id: WindowId, cursor: CursorKind) -> Result<(), GuiError> {
        let entry = self.app.windows.get(&id).ok_or(GuiError::Closed)?;
        entry.winit_window.set_cursor(to_winit_cursor(cursor));
        Ok(())
    }

    pub fn measure_text(
        &mut self,
        text: &str,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
    ) -> (f32, f32) {
        self.renderer
            .measure_text(text, font_size, bold, italic, monospace)
    }

    pub fn set_menu(&mut self, id: WindowId, menus: Vec<MenuSpec>) -> Result<(), GuiError> {
        let Some(entry) = self.app.windows.get_mut(&id) else {
            return Err(GuiError::Closed);
        };
        entry.menus = menus;
        Ok(())
    }

    pub fn load_font_bytes(&mut self, id: WindowId, data: Vec<u8>) -> Result<usize, GuiError> {
        if !self.app.windows.contains_key(&id) {
            return Err(GuiError::Closed);
        }
        self.renderer.load_font_bytes(data)
    }

    pub fn render_png(&mut self, id: WindowId) -> Result<Vec<u8>, GuiError> {
        if let Some(pixmap) = self.last_pixmaps.get(&id) {
            return Renderer::encode_png(pixmap);
        }
        let (lw, lh, sf) = self
            .app
            .windows
            .get(&id)
            .map(|e| (e.logical_width, e.logical_height, e.scale_factor))
            .ok_or(GuiError::Closed)?;
        let blank = self.renderer.render_frame(lw, lh, sf, &[])?;
        Renderer::encode_png(&blank)
    }

    pub fn clipboard_get(&self, id: WindowId) -> Result<String, GuiError> {
        if !self.app.windows.contains_key(&id) {
            return Err(GuiError::Closed);
        }
        let mut cb = arboard::Clipboard::new()
            .map_err(|e| GuiError::ClipboardFailed(format!("clipboard unavailable: {e}")))?;
        cb.get_text()
            .map_err(|e| GuiError::ClipboardFailed(format!("clipboard read failed: {e}")))
    }

    pub fn clipboard_set(&self, id: WindowId, text: &str) -> Result<(), GuiError> {
        if !self.app.windows.contains_key(&id) {
            return Err(GuiError::Closed);
        }
        let mut cb = arboard::Clipboard::new()
            .map_err(|e| GuiError::ClipboardFailed(format!("clipboard unavailable: {e}")))?;
        cb.set_text(text.to_owned())
            .map_err(|e| GuiError::ClipboardFailed(format!("clipboard write failed: {e}")))
    }

    pub fn close_window(&mut self, id: WindowId) {
        let _ = self.app.windows.remove(&id);
        let _ = self.last_pixmaps.remove(&id);
    }
}

fn push_window_event(entry: &mut RealWindowEntry, ev: &GuiEvent) {
    if entry.pending_events.len() < 4096 {
        entry.pending_events.push_back(encode_gui_event(ev));
    }
}

const fn to_winit_cursor(cursor: CursorKind) -> CursorIcon {
    match cursor {
        CursorKind::Default => CursorIcon::Default,
        CursorKind::Pointer => CursorIcon::Pointer,
        CursorKind::Text => CursorIcon::Text,
        CursorKind::Wait => CursorIcon::Wait,
        CursorKind::Crosshair => CursorIcon::Crosshair,
        CursorKind::NotAllowed => CursorIcon::NotAllowed,
        CursorKind::Grab => CursorIcon::Grab,
        CursorKind::Grabbing => CursorIcon::Grabbing,
        CursorKind::EwResize => CursorIcon::EwResize,
        CursorKind::NsResize => CursorIcon::NsResize,
    }
}

fn translate_window_event(
    event: &WindowEvent,
    scale: f32,
    mods: KeyModifiers,
    cursor_x: &mut f32,
    cursor_y: &mut f32,
    menus: &[MenuSpec],
) -> Vec<GuiEvent> {
    let sf = scale.max(0.5);
    match event {
        WindowEvent::CloseRequested => vec![GuiEvent::CloseRequested],
        WindowEvent::RedrawRequested => vec![GuiEvent::RedrawRequested],
        WindowEvent::Focused(focused) => vec![GuiEvent::FocusChanged { focused: *focused }],
        WindowEvent::CursorMoved { position, .. } => {
            *cursor_x = (position.x as f32) / sf;
            *cursor_y = (position.y as f32) / sf;
            vec![GuiEvent::MouseMove {
                x: *cursor_x,
                y: *cursor_y,
                mods,
            }]
        }
        WindowEvent::MouseInput { state, button, .. } => {
            let btn = match button {
                WinitMouseButton::Left => MouseButton::Left,
                WinitMouseButton::Right => MouseButton::Right,
                WinitMouseButton::Middle => MouseButton::Middle,
                _ => MouseButton::Other,
            };
            let ev = match state {
                ElementState::Pressed => GuiEvent::MouseDown {
                    x: *cursor_x,
                    y: *cursor_y,
                    button: btn,
                    mods,
                },
                ElementState::Released => GuiEvent::MouseUp {
                    x: *cursor_x,
                    y: *cursor_y,
                    button: btn,
                    mods,
                },
            };
            vec![ev]
        }
        WindowEvent::MouseWheel { delta, .. } => {
            let (dx, dy) = match delta {
                MouseScrollDelta::LineDelta(lx, ly) => (*lx * 40.0, *ly * 40.0),
                MouseScrollDelta::PixelDelta(px) => ((px.x as f32) / sf, (px.y as f32) / sf),
            };
            vec![GuiEvent::Scroll { dx, dy, mods }]
        }
        WindowEvent::KeyboardInput { event: kev, .. } => {
            let key_name = key_to_name(&kev.logical_key, kev.physical_key);
            let mut out = Vec::with_capacity(2);
            match kev.state {
                ElementState::Pressed => {
                    if let Some(menu_id) = match_menu_shortcut(menus, &key_name, mods) {
                        out.push(GuiEvent::MenuTriggered { id: menu_id });
                    } else {
                        out.push(GuiEvent::KeyDown {
                            key: key_name,
                            mods,
                            repeat: kev.repeat,
                        });
                        if !mods.ctrl
                            && !mods.alt
                            && !mods.meta
                            && let Some(ref txt) = kev.text
                            && !txt.is_empty()
                            && txt.chars().all(|c| !c.is_control())
                        {
                            out.push(GuiEvent::TextInput {
                                text: txt.to_string(),
                            });
                        }
                    }
                }
                ElementState::Released => {
                    out.push(GuiEvent::KeyUp {
                        key: key_name,
                        mods,
                    });
                }
            }
            out
        }
        WindowEvent::DroppedFile(path) => vec![GuiEvent::FileDropped {
            path: path.to_string_lossy().into_owned(),
        }],
        _ => Vec::new(),
    }
}

fn key_to_name(logical: &Key, physical: PhysicalKey) -> String {
    match logical {
        Key::Named(named) => match named {
            NamedKey::Enter => "Enter".to_string(),
            NamedKey::Backspace => "Backspace".to_string(),
            NamedKey::Delete => "Delete".to_string(),
            NamedKey::Tab => "Tab".to_string(),
            NamedKey::Escape => "Escape".to_string(),
            NamedKey::Space => "Space".to_string(),
            NamedKey::ArrowLeft => "ArrowLeft".to_string(),
            NamedKey::ArrowRight => "ArrowRight".to_string(),
            NamedKey::ArrowUp => "ArrowUp".to_string(),
            NamedKey::ArrowDown => "ArrowDown".to_string(),
            NamedKey::Home => "Home".to_string(),
            NamedKey::End => "End".to_string(),
            NamedKey::PageUp => "PageUp".to_string(),
            NamedKey::PageDown => "PageDown".to_string(),
            _ => format!("{named:?}"),
        },
        Key::Character(s) => s.to_string(),
        _ => match physical {
            PhysicalKey::Code(KeyCode::Enter) => "Enter".to_string(),
            other => format!("{other:?}"),
        },
    }
}
