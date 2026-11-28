use std::collections::VecDeque;

use tiny_skia::Pixmap;

use crate::protocol::{
    CursorKind, GuiError, GuiEvent, MAX_WINDOW_DIM, MenuSpec, decode_draw_stream, decode_gui_event,
    encode_gui_event,
};
use crate::renderer::Renderer;

/// Deterministic headless window used by `Display.fake` tests and examples.
pub struct FakeWindow {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub cursor: CursorKind,
    pub clipboard: String,
    pub menus: Vec<MenuSpec>,
    pub dialog_responses: VecDeque<Option<String>>,
    pub closed: bool,
    pub last_pixmap: Option<Pixmap>,
    pub event_queue: VecDeque<Vec<u8>>,
    pub renderer: Renderer,
}

impl FakeWindow {
    /// Opens a deterministic headless window initialized with scripted binary events.
    pub fn open(
        title: String,
        width: i64,
        height: i64,
        _min_width: i64,
        _min_height: i64,
        _resizable: bool,
        scripted_events: Vec<Vec<u8>>,
    ) -> Result<Self, GuiError> {
        let w = u32::try_from(width)
            .ok()
            .filter(|&v| v > 0 && v <= MAX_WINDOW_DIM)
            .ok_or_else(|| GuiError::WindowFailed(format!("invalid window width {width}")))?;
        let h = u32::try_from(height)
            .ok()
            .filter(|&v| v > 0 && v <= MAX_WINDOW_DIM)
            .ok_or_else(|| GuiError::WindowFailed(format!("invalid window height {height}")))?;
        Ok(Self {
            title,
            width: w,
            height: h,
            scale: 1.0,
            cursor: CursorKind::Default,
            clipboard: String::new(),
            menus: Vec::new(),
            dialog_responses: VecDeque::new(),
            closed: false,
            last_pixmap: None,
            event_queue: VecDeque::from(scripted_events),
            renderer: Renderer::new(),
        })
    }

    /// Decodes `stream`, renders onto an offscreen `tiny-skia` pixmap, and retains it for `render_png`.
    pub fn present(&mut self, stream: &[u8]) -> Result<(), GuiError> {
        if self.closed {
            return Err(GuiError::Closed);
        }
        let cmds = decode_draw_stream(stream)?;
        let pixmap = self
            .renderer
            .render_frame(self.width, self.height, self.scale, &cmds)?;
        self.last_pixmap = Some(pixmap);
        Ok(())
    }

    /// Pops the next scripted binary event from the queue (one event per poll so `Resized` takes effect deterministically).
    pub fn poll_events(&mut self) -> Result<Vec<Vec<u8>>, GuiError> {
        if self.closed {
            return Err(GuiError::Closed);
        }
        let Some(raw) = self.event_queue.pop_front() else {
            return Ok(Vec::new());
        };
        if let Ok(GuiEvent::Resized {
            width,
            height,
            scale,
        }) = decode_gui_event(&raw)
        {
            self.width = width;
            self.height = height;
            self.scale = scale;
        }
        Ok(vec![raw])
    }

    /// Enqueues a host-level `GuiEvent` (used in Rust unit tests).
    pub fn push_event(&mut self, ev: &GuiEvent) {
        self.event_queue.push_back(encode_gui_event(ev));
    }

    /// Encodes the most recently presented frame (or a transparent blank frame) to PNG bytes.
    pub fn render_png(&mut self) -> Result<Vec<u8>, GuiError> {
        if let Some(ref pixmap) = self.last_pixmap {
            return Renderer::encode_png(pixmap);
        }
        let blank = self
            .renderer
            .render_frame(self.width, self.height, self.scale, &[])?;
        Renderer::encode_png(&blank)
    }

    /// Measures text with the shared `cosmic-text` font system.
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

    pub fn set_menu(&mut self, menus: Vec<MenuSpec>) {
        self.menus = menus;
    }

    pub fn menus(&self) -> &[MenuSpec] {
        &self.menus
    }

    pub fn set_dialog_responses(&mut self, responses: Vec<Option<String>>) {
        self.dialog_responses = responses.into_iter().collect();
    }

    pub fn pop_dialog_response(&mut self) -> Option<String> {
        self.dialog_responses.pop_front().flatten()
    }

    pub fn load_font_bytes(&mut self, data: Vec<u8>) -> Result<usize, GuiError> {
        self.renderer.load_font_bytes(data)
    }
}
