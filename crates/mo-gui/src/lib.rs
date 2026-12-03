#![forbid(unsafe_code)]

pub mod backend_fake;
#[cfg(feature = "windowing")]
pub mod backend_winit;
pub mod dialogs;
pub mod inspect;
pub mod protocol;
pub mod renderer;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use backend_fake::FakeWindow;
pub use dialogs::FileDialogMode;
#[cfg(unix)]
pub use inspect::DisplayInspectServer;
pub use inspect::{DisplayInspectRegistry, DrawCmdInfo, WindowInspectInfo};
pub use protocol::{
    CursorKind, DRAW_STREAM_MAGIC, DRAW_STREAM_VERSION, DrawCmd, GradientStop, GuiError, GuiEvent,
    KeyModifiers, MAX_DRAW_COMMANDS, MAX_DRAW_STREAM_BYTES, MAX_MENU_ITEMS, MAX_MENUS,
    MAX_POLYLINE_POINTS, MAX_WINDOW_DIM, MENU_STREAM_MAGIC, MenuItemSpec, MenuSpec, MouseButton,
    decode_draw_stream, decode_gui_event, decode_menu_stream, encode_draw_cmds, encode_gui_event,
    encode_menu_stream, match_menu_shortcut,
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
    inspector: Option<Arc<Mutex<DisplayInspectRegistry>>>,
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
            inspector: None,
            #[cfg(feature = "windowing")]
            real: None,
        }
    }

    /// Attaches a live read-only inspector registry (`--inspect-socket`).
    pub fn set_inspector(&mut self, registry: Arc<Mutex<DisplayInspectRegistry>>) {
        self.inspector = Some(registry);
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
        self.open_window_with_dialogs(
            fake,
            title,
            width,
            height,
            min_width,
            min_height,
            resizable,
            scripted_events,
            Vec::new(),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors raw hostop window creation parameters plus fake dialog queue"
    )]
    pub fn open_window_with_dialogs(
        &mut self,
        fake: bool,
        title: String,
        width: i64,
        height: i64,
        min_width: i64,
        min_height: i64,
        resizable: bool,
        scripted_events: Vec<Vec<u8>>,
        dialog_responses: Vec<Option<String>>,
    ) -> Result<GuiWindowId, GuiError> {
        let id = GuiWindowId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);

        if fake {
            let title_copy = title.clone();
            let mut win = FakeWindow::open(
                title,
                width,
                height,
                min_width,
                min_height,
                resizable,
                scripted_events,
            )?;
            win.set_dialog_responses(dialog_responses);
            let (ww, wh, sc) = (win.width, win.height, win.scale);
            let _ = self.windows.insert(id, WindowSlot::Fake(Box::new(win)));
            if let Some(ref reg) = self.inspector {
                reg.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_open(id.0, title_copy, ww, wh, sc);
            }
            return Ok(id);
        }

        let _ = dialog_responses;
        #[cfg(feature = "windowing")]
        {
            let title_copy = title.clone();
            let backend = self
                .real
                .get_or_insert_with(backend_winit::RealGuiBackend::new);
            let real_id =
                backend.open_window(title, width, height, min_width, min_height, resizable)?;
            let (ww, wh) = backend.size(real_id);
            let sc = backend.scale_factor(real_id);
            let _ = self.windows.insert(id, WindowSlot::Real(real_id));
            if let Some(ref reg) = self.inspector {
                reg.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_open(id.0, title_copy, ww, wh, sc);
            }
            Ok(id)
        }
        #[cfg(not(feature = "windowing"))]
        {
            let _ = (min_width, min_height, resizable, scripted_events);
            Err(GuiError::HeadlessBuild(
                "mo was built without the `experimental-gui` windowing feature; use Display.fake or rebuild with `--features experimental-gui`".to_string(),
            ))
        }
    }

    /// Decodes a binary draw stream and presents the frame to the target window.
    pub fn present(&mut self, id: GuiWindowId, stream: &[u8]) -> Result<(), GuiError> {
        let start = Instant::now();
        let res = match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) => fake.present(stream),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.present(*real_id, stream)
            }
            None => Err(GuiError::Closed),
        };
        if res.is_ok()
            && let Some(ref reg) = self.inspector
            && let Ok(cmds) = decode_draw_stream(stream)
        {
            reg.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_present(id.0, &cmds, start.elapsed().as_micros() as u64);
        }
        res
    }

    /// Polls pending events for `id`, waiting up to `timeout` on real OS windows.
    pub fn poll_events(
        &mut self,
        id: GuiWindowId,
        timeout: Duration,
    ) -> Result<Vec<Vec<u8>>, GuiError> {
        let res = match self.windows.get_mut(&id) {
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
        };
        if let Ok(ref evs) = res
            && !evs.is_empty()
            && let Some(ref reg) = self.inspector
        {
            reg.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_events(id.0, evs);
        }
        res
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

    /// Runs a native file/folder chooser dialog (or pops a scripted fake response).
    pub fn file_dialog(
        &mut self,
        id: GuiWindowId,
        mode: FileDialogMode,
        title: &str,
        default_name: &str,
        filter_ext: &str,
    ) -> Result<Option<String>, GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => {
                let _ = (mode, title, default_name, filter_ext);
                Ok(fake.pop_dialog_response())
            }
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(_)) => {
                dialogs::run_native_file_dialog(mode, title, default_name, filter_ext)
                    .map_err(GuiError::WindowFailed)
            }
            None => {
                let _ = (mode, title, default_name, filter_ext);
                Err(GuiError::Closed)
            }
        }
    }

    /// Decodes a `MOMN` menu bar stream and binds its menus and shortcuts to `id`.
    pub fn set_menu(&mut self, id: GuiWindowId, stream: &[u8]) -> Result<(), GuiError> {
        let menus = decode_menu_stream(stream)?;
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => {
                fake.set_menu(menus);
                Ok(())
            }
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.set_menu(*real_id, menus)
            }
            None => Err(GuiError::Closed),
        }
    }

    /// Validates and loads custom font bytes (TTF/OTF/TTC) into the window's renderer.
    pub fn load_font_bytes(&mut self, id: GuiWindowId, data: Vec<u8>) -> Result<usize, GuiError> {
        match self.windows.get_mut(&id) {
            Some(WindowSlot::Fake(fake)) if !fake.closed => fake.load_font_bytes(data),
            Some(WindowSlot::Fake(_)) => Err(GuiError::Closed),
            #[cfg(feature = "windowing")]
            Some(WindowSlot::Real(real_id)) => {
                let Some(ref mut backend) = self.real else {
                    return Err(GuiError::Closed);
                };
                backend.load_font_bytes(*real_id, data)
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

    #[test]
    fn menu_stream_round_trip_and_shortcuts() {
        let menus = vec![MenuSpec {
            label: "File".to_string(),
            items: vec![
                MenuItemSpec {
                    id: "file.open".to_string(),
                    label: "Open...".to_string(),
                    shortcut: "CmdOrCtrl+O".to_string(),
                    enabled: true,
                    separator: false,
                },
                MenuItemSpec {
                    id: "sep1".to_string(),
                    label: String::new(),
                    shortcut: String::new(),
                    enabled: true,
                    separator: true,
                },
                MenuItemSpec {
                    id: "file.disabled".to_string(),
                    label: "Disabled".to_string(),
                    shortcut: "Ctrl+Shift+D".to_string(),
                    enabled: false,
                    separator: false,
                },
                MenuItemSpec {
                    id: "tab.reopen".to_string(),
                    label: "Reopen Closed Tab".to_string(),
                    shortcut: "Ctrl+Shift+T".to_string(),
                    enabled: true,
                    separator: false,
                },
            ],
        }];
        let bytes = encode_menu_stream(&menus);
        assert!(bytes.starts_with(&MENU_STREAM_MAGIC));
        let decoded = decode_menu_stream(&bytes).expect("decode menu stream");
        assert_eq!(decoded, menus);

        let primary_mods = KeyModifiers {
            shift: false,
            ctrl: !cfg!(target_os = "macos"),
            alt: false,
            meta: cfg!(target_os = "macos"),
        };
        assert_eq!(
            match_menu_shortcut(&decoded, "o", primary_mods),
            Some("file.open".to_string())
        );

        let shift_ctrl = KeyModifiers {
            shift: true,
            ctrl: true,
            alt: false,
            meta: false,
        };
        assert_eq!(
            match_menu_shortcut(&decoded, "t", shift_ctrl),
            Some("tab.reopen".to_string())
        );
        // Disabled items must never fire.
        assert_eq!(match_menu_shortcut(&decoded, "d", shift_ctrl), None);

        assert!(matches!(
            decode_menu_stream(b"BADMENU"),
            Err(GuiError::InvalidDrawStream(_))
        ));
    }

    #[test]
    fn draw_text_font_and_menu_event_round_trip() {
        let ev = GuiEvent::MenuTriggered {
            id: "file.save".to_string(),
        };
        let ev_bytes = encode_gui_event(&ev);
        assert_eq!(decode_gui_event(&ev_bytes).expect("decode"), ev);

        let cmds = vec![
            DrawCmd::Clear { color: 0xFFFF_FFFF },
            DrawCmd::DrawTextFont {
                x: 12.0,
                y: 20.0,
                text: "Custom Font".to_string(),
                font_family: "Test Sans".to_string(),
                color: 0x1122_33FF,
                font_size: 18.0,
                bold: true,
                italic: false,
                monospace: false,
                underline: true,
            },
        ];
        let stream = encode_draw_cmds(&cmds);
        let decoded = decode_draw_stream(&stream).expect("decode DrawTextFont");
        assert_eq!(decoded, cmds);
    }

    #[test]
    fn fake_dialogs_set_menu_and_font_validation() {
        let mut mgr = DisplayManager::new();
        let scripted = vec![encode_gui_event(&GuiEvent::MenuTriggered {
            id: "file.open".to_string(),
        })];
        let win = mgr
            .open_window_with_dialogs(
                true,
                "Dialog Test".to_string(),
                400,
                300,
                0,
                0,
                true,
                scripted,
                vec![
                    Some("/tmp/chosen.html".to_string()),
                    None,
                    Some("/tmp/save.html".to_string()),
                ],
            )
            .expect("open fake window with dialogs");

        let evs = mgr.poll_events(win, Duration::ZERO).expect("poll");
        assert_eq!(evs.len(), 1);
        assert_eq!(
            decode_gui_event(&evs[0]).expect("ev"),
            GuiEvent::MenuTriggered {
                id: "file.open".to_string()
            }
        );

        let menu_bytes = encode_menu_stream(&[MenuSpec {
            label: "File".to_string(),
            items: vec![MenuItemSpec {
                id: "file.open".to_string(),
                label: "Open".to_string(),
                shortcut: "Ctrl+O".to_string(),
                enabled: true,
                separator: false,
            }],
        }]);
        mgr.set_menu(win, &menu_bytes).expect("set_menu");
        assert!(mgr.set_menu(win, b"NOPE").is_err());

        assert_eq!(
            mgr.file_dialog(win, FileDialogMode::OpenFile, "Open", "", "html")
                .expect("dialog 1"),
            Some("/tmp/chosen.html".to_string())
        );
        assert_eq!(
            mgr.file_dialog(win, FileDialogMode::OpenFolder, "Folder", "", "")
                .expect("dialog 2"),
            None
        );
        assert_eq!(
            mgr.file_dialog(win, FileDialogMode::SaveFile, "Save", "out.html", "html")
                .expect("dialog 3"),
            Some("/tmp/save.html".to_string())
        );
        // Empty queue falls back cleanly to Ok(None).
        assert_eq!(
            mgr.file_dialog(win, FileDialogMode::OpenFile, "Extra", "", "")
                .expect("dialog 4"),
            None
        );

        assert!(mgr.load_font_bytes(win, Vec::new()).is_err());
        assert!(
            mgr.load_font_bytes(win, b"not a real font".to_vec())
                .is_err()
        );

        if let Ok(ttf) =
            std::fs::read("/usr/share/fonts/opentype/ipafont-gothic/ipag.ttf").or_else(|_| {
                std::fs::read("/usr/share/fonts/truetype/ancient-scripts/Symbola_hint.ttf")
            })
        {
            let count = mgr.load_font_bytes(win, ttf).expect("load system ttf");
            assert!(count >= 1);
        }

        let cmds = encode_draw_cmds(&[
            DrawCmd::Clear { color: 0xFFFF_FFFF },
            DrawCmd::DrawTextFont {
                x: 8.0,
                y: 10.0,
                text: "Font Test".to_string(),
                font_family: "IPAGothic".to_string(),
                color: 0x0000_00FF,
                font_size: 14.0,
                bold: false,
                italic: false,
                monospace: false,
                underline: false,
            },
        ]);
        mgr.present(win, &cmds).expect("present DrawTextFont");
        let png = mgr.render_png(win).expect("render png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        assert!(mgr.close_window(win));
        assert_eq!(
            mgr.file_dialog(win, FileDialogMode::OpenFile, "Closed", "", ""),
            Err(GuiError::Closed)
        );
    }
}
