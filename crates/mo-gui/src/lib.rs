#![forbid(unsafe_code)]

pub mod backend_fake;
#[cfg(feature = "windowing")]
pub mod backend_winit;
pub mod protocol;
pub mod renderer;

use std::collections::HashMap;
use std::time::Duration;

pub use backend_fake::FakeWindow;
pub use protocol::{
    CursorKind, DRAW_STREAM_MAGIC, DRAW_STREAM_VERSION, DrawCmd, GradientStop, GuiError, GuiEvent,
    KeyModifiers, MAX_DRAW_COMMANDS, MAX_DRAW_STREAM_BYTES, MAX_POLYLINE_POINTS, MAX_WINDOW_DIM,
    MouseButton, decode_draw_stream, decode_gui_event, encode_draw_cmds, encode_gui_event,
};
pub use renderer::Renderer;

/// Opaque window identifier returned by [`DisplayManager::open_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GuiWindowId(pub u64);

enum WindowSlot {
    Fake(Box<FakeWindow>),
    #[cfg(feature = "windowing")]
    Real(winit::window::WindowId),
}

/// Manages open GUI windows across real OS backends and deterministic headless `FakeWindow`s.
pub struct DisplayManager {
    next_id: u64,
    windows: HashMap<GuiWindowId, WindowSlot>,
    #[cfg(feature = "windowing")]
    real: Option<backend_winit::RealGuiBackend>,
}

impl Default for DisplayManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayManager {
    /// Creates an empty display manager without initializing any OS windowing subsystem.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: 1,
            windows: HashMap::new(),
            #[cfg(feature = "windowing")]
            real: None,
        }
    }

    /// Opens a real OS window (`fake == false`) or a deterministic headless `FakeWindow` (`fake == true`).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the 7-argument Display.open_raw host boundary plus the fake selector"
    )]
    pub fn open_window(
        &mut self,
        fake: bool,
        title: String,
        width: i64,
        height: i64,
        min_width: i64,
        min_height: i64,
        resizable: bool,
        scripted_events: Vec<Vec<u8>>,
    ) -> Result<GuiWindowId, GuiError> {
        let id = GuiWindowId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);

        if fake {
            let win = FakeWindow::open(
                title,
                width,
                height,
                min_width,
                min_height,
                resizable,
                scripted_events,
            )?;
            let _ = self.windows.insert(id, WindowSlot::Fake(Box::new(win)));
            return Ok(id);
        }

        #[cfg(feature = "windowing")]
        {
            let backend = self
                .real
                .get_or_insert_with(backend_winit::RealGuiBackend::new);
            let real_id =
                backend.open_window(title, width, height, min_width, min_height, resizable)?;
            let _ = self.windows.insert(id, WindowSlot::Real(real_id));
            Ok(id)
        }
        #[cfg(not(feature = "windowing"))]
        {
            let _ = (min_width, min_height, resizable, scripted_events);
            Err(GuiError::HeadlessBuild(
                "mo was built without the `gui` windowing feature; use Display.fake or rebuild with `--features gui`".to_string(),
            ))
        }
    }

    /// Decodes a binary draw stream and presents the frame to the target window.
    pub fn present(&mut self, id: GuiWindowId, stream: &[u8]) -> Result<(), GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) => fake.present(stream),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.present(*real_id, stream)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Polls pending events for `id`, waiting up to `timeout` on real OS windows.
    pub fn poll_events(
        &mut self,
        id: GuiWindowId,
        timeout: Duration,
    ) -> Result<Vec<Vec<u8>>, GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) => {
                let _ = timeout;
                fake.poll_events()
            }
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.poll_events(*real_id, timeout)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Returns the logical `(width, height)` in pixels for an open window.
    pub fn size(&self, id: GuiWindowId) -> Result<(u32, u32), GuiError> {
        match self.windows.get(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => Ok((fake.width, fake.height)),
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                Ok(backend.size(*real_id))
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Returns the window's HiDPI scale factor.
    pub fn scale_factor(&self, id: GuiWindowId) -> Result<f32, GuiError> {
        match self.windows.get(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => Ok(fake.scale),
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                Ok(backend.scale_factor(*real_id))
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Updates the window title.
    pub fn set_title(&mut self, id: GuiWindowId, title: &str) -> Result<(), GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => {
                fake.title = title.to_string();
                Ok(())
            }
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.set_title(*real_id, title)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Sets the pointer cursor shape for an open window.
    pub fn set_cursor(&mut self, id: GuiWindowId, cursor: CursorKind) -> Result<(), GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => {
                fake.cursor = cursor;
                Ok(())
            }
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.set_cursor(*real_id, cursor)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Measures text dimensions in logical pixels using the shared `cosmic-text` font system.
    pub fn measure_text(
        &mut self,
        id: GuiWindowId,
        text: &str,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
    ) -> Result<(f32, f32), GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => {
                Ok(fake.measure_text(text, font_size, bold, italic, monospace))
            }
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(_real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                Ok(backend.measure_text(text, font_size, bold, italic, monospace))
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Reads UTF-8 text from the clipboard (in-memory on `FakeWindow`, OS clipboard on real windows).
    pub fn clipboard_get(&mut self, id: GuiWindowId) -> Result<String, GuiError> {
        match self.windows.get(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => Ok(fake.clipboard.clone()),
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.clipboard_get(*real_id)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Writes UTF-8 text to the clipboard (in-memory on `FakeWindow`, OS clipboard on real windows).
    pub fn clipboard_set(&mut self, id: GuiWindowId, text: &str) -> Result<(), GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => {
                fake.clipboard = text.to_string();
                Ok(())
            }
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.clipboard_set(*real_id, text)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Encodes the window's most recently presented frame as a PNG image.
    pub fn render_png(&mut self, id: GuiWindowId) -> Result<Vec<u8>, GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) => fake.render_png(),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.render_png(*real_id)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Closes an open window, returning `true` if the window was open.
    pub fn close_window(&mut self, id: GuiWindowId) -> bool {
        match self.windows.remove(&id) {
            Some(WindowSlot::Fake(mut fake)) => {
                fake.closed = true;
                true
            }
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                if let Some(ref mut backend) = self.real {
                    backend.close_window(real_id);
                }
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_cmd_round_trip_all_variants() {
        let cmds = vec![
            DrawCmd::Clear { color: 0x1020_30FF },
            DrawCmd::FillRect {
                x: 10.5,
                y: 20.25,
                w: 100.0,
                h: 50.0,
                color: 0xAABB_CCFF,
                radius: 0.0,
            },
            DrawCmd::FillRect {
                x: 5.0,
                y: 6.0,
                w: 40.0,
                h: 30.0,
                color: 0x1122_3380,
                radius: 6.0,
            },
            DrawCmd::StrokeRect {
                x: 1.0,
                y: 2.0,
                w: 30.0,
                h: 20.0,
                color: 0x00FF_00FF,
                line_width: 2.0,
                radius: 4.0,
            },
            DrawCmd::FillLinearGradient {
                x: 0.0,
                y: 0.0,
                w: 64.0,
                h: 16.0,
                radius: 4.0,
                angle_deg: 90.0,
                stops: vec![
                    GradientStop {
                        pos: 0.0,
                        color: 0x0000_00FF,
                    },
                    GradientStop {
                        pos: 1.0,
                        color: 0xFFFF_FFFF,
                    },
                ],
            },
            DrawCmd::DrawText {
                x: 10.0,
                y: 12.0,
                text: "Hello, Mo!".to_string(),
                color: 0xFFFF_FFFF,
                font_size: 16.0,
                bold: true,
                italic: false,
                monospace: true,
                underline: true,
            },
            DrawCmd::DrawLine {
                x1: 0.0,
                y1: 0.0,
                x2: 20.0,
                y2: 20.0,
                color: 0x0000_FFFF,
                line_width: 1.0,
            },
            DrawCmd::PushClip {
                x: 1.0,
                y: 1.0,
                w: 50.0,
                h: 50.0,
                radius: 4.0,
            },
            DrawCmd::PopClip,
            DrawCmd::PushOpacity { alpha: 0.5 },
            DrawCmd::PopOpacity,
            DrawCmd::BoxShadow {
                x: 8.0,
                y: 8.0,
                w: 40.0,
                h: 20.0,
                radius: 4.0,
                dx: 0.0,
                dy: 2.0,
                blur: 6.0,
                color: 0x0000_0040,
            },
            DrawCmd::FillCircle {
                cx: 50.0,
                cy: 50.0,
                r: 12.0,
                color: 0xFFFF_00FF,
            },
            DrawCmd::StrokeCircle {
                cx: 60.0,
                cy: 60.0,
                r: 10.0,
                color: 0xFF00_00FF,
                line_width: 1.5,
            },
            DrawCmd::DrawPolyline {
                points: vec![(0.0, 0.0), (10.0, 0.0), (5.0, 10.0)],
                fill_color: Some(0x00FF_FFFF),
                stroke_color: Some(0x0F17_2AFF),
                line_width: 1.5,
                closed: true,
            },
            DrawCmd::DrawImage {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
                img_w: 1,
                img_h: 1,
                rgba: vec![255, 0, 0, 255],
            },
        ];
        let encoded = encode_draw_cmds(&cmds);
        let decoded = decode_draw_stream(&encoded).expect("draw stream decodes");
        assert_eq!(decoded, cmds);
    }

    #[test]
    fn gui_event_round_trip_all_variants() {
        let mods = KeyModifiers {
            shift: true,
            ctrl: false,
            alt: true,
            meta: false,
        };
        let events = vec![
            GuiEvent::CloseRequested,
            GuiEvent::Resized {
                width: 1024,
                height: 768,
                scale: 2.0,
            },
            GuiEvent::RedrawRequested,
            GuiEvent::FocusChanged { focused: true },
            GuiEvent::MouseMove {
                x: 12.5,
                y: 34.25,
                mods,
            },
            GuiEvent::MouseDown {
                x: 10.0,
                y: 20.0,
                button: MouseButton::Left,
                mods,
            },
            GuiEvent::MouseUp {
                x: 15.0,
                y: 25.0,
                button: MouseButton::Right,
                mods,
            },
            GuiEvent::Scroll {
                dx: 0.0,
                dy: -120.0,
                mods,
            },
            GuiEvent::KeyDown {
                key: "Enter".to_string(),
                mods,
                repeat: true,
            },
            GuiEvent::KeyUp {
                key: "Escape".to_string(),
                mods: KeyModifiers::default(),
            },
            GuiEvent::TextInput {
                text: "abc€".to_string(),
            },
            GuiEvent::FileDropped {
                path: "/tmp/example.html".to_string(),
            },
        ];
        for ev in events {
            let enc = encode_gui_event(&ev);
            let dec = decode_gui_event(&enc).expect("event decodes");
            assert_eq!(dec, ev);
        }
    }

    #[test]
    fn fake_display_renders_png_and_tracks_state() {
        let mut mgr = DisplayManager::new();
        let scripted = vec![encode_gui_event(&GuiEvent::Resized {
            width: 320,
            height: 240,
            scale: 1.5,
        })];
        let win = mgr
            .open_window(true, "Test".to_string(), 200, 100, 100, 80, true, scripted)
            .expect("open fake window");

        assert_eq!(mgr.size(win), Ok((200, 100)));
        assert_eq!(mgr.scale_factor(win), Ok(1.0));

        let evs = mgr
            .poll_events(win, Duration::from_millis(0))
            .expect("poll");
        assert_eq!(evs.len(), 1);
        assert_eq!(mgr.size(win), Ok((320, 240)));
        assert_eq!(mgr.scale_factor(win), Ok(1.5));

        let cmds = vec![
            DrawCmd::Clear { color: 0x1E29_3BFF },
            DrawCmd::FillRect {
                x: 16.0,
                y: 16.0,
                w: 120.0,
                h: 40.0,
                color: 0x38BD_F8FF,
                radius: 8.0,
            },
            DrawCmd::DrawText {
                x: 24.0,
                y: 26.0,
                text: "Mo GUI".to_string(),
                color: 0x0F17_2AFF,
                font_size: 16.0,
                bold: true,
                italic: false,
                monospace: false,
                underline: false,
            },
        ];
        let stream = encode_draw_cmds(&cmds);
        mgr.present(win, &stream).expect("present");
        let png = mgr.render_png(win).expect("render png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 64);

        let (tw, th) = mgr
            .measure_text(win, "Mo GUI", 16.0, false, false, false)
            .expect("measure_text");
        assert!(tw > 10.0 && th >= 16.0);

        mgr.clipboard_set(win, "copied!").expect("clipboard_set");
        assert_eq!(mgr.clipboard_get(win).as_deref(), Ok("copied!"));

        assert!(mgr.close_window(win));
        assert!(!mgr.close_window(win));
        assert_eq!(mgr.size(win), Err(GuiError::Closed));
    }

    #[test]
    fn invalid_draw_stream_fails_cleanly() {
        assert!(matches!(
            decode_draw_stream(b"BAD!"),
            Err(GuiError::InvalidDrawStream(_))
        ));
        assert!(matches!(
            decode_draw_stream(b"MODR\x00\x02\x00\x00"),
            Err(GuiError::InvalidDrawStream(_))
        ));
    }
}
