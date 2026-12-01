//! Live read-only `Display` inspector (`--inspect-socket PATH`):
//! captures last presented draw tree with bounding boxes, FPS/frame timings,
//! recent input event log, and front-to-back hit-test queries.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::protocol::{DrawCmd, GuiEvent, decode_gui_event};

const MAX_INSPECT_EVENTS: usize = 128;

#[derive(Debug, Clone)]
pub struct DrawCmdInfo {
    pub index: usize,
    pub kind: &'static str,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color: Option<u32>,
    pub text: Option<String>,
}

impl DrawCmdInfo {
    fn contains(&self, px: f32, py: f32) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px <= self.x + self.w
            && py >= self.y
            && py <= self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct WindowInspectInfo {
    pub id: u64,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub closed: bool,
    pub frame_count: u64,
    pub last_frame_us: u64,
    pub fps: f64,
    pub draw_cmds: Vec<DrawCmdInfo>,
    pub recent_events: VecDeque<String>,
    pub last_present: Option<Instant>,
}

#[derive(Default)]
pub struct DisplayInspectRegistry {
    windows: BTreeMap<u64, WindowInspectInfo>,
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn cmd_to_info(index: usize, cmd: &DrawCmd, win_w: f32, win_h: f32) -> DrawCmdInfo {
    match cmd {
        DrawCmd::Clear { color } => DrawCmdInfo {
            index,
            kind: "Clear",
            x: 0.0,
            y: 0.0,
            w: win_w,
            h: win_h,
            color: Some(*color),
            text: None,
        },
        DrawCmd::FillRect {
            x, y, w, h, color, ..
        } => DrawCmdInfo {
            index,
            kind: "FillRect",
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            color: Some(*color),
            text: None,
        },
        DrawCmd::StrokeRect {
            x, y, w, h, color, ..
        } => DrawCmdInfo {
            index,
            kind: "StrokeRect",
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            color: Some(*color),
            text: None,
        },
        DrawCmd::FillLinearGradient { x, y, w, h, .. } => DrawCmdInfo {
            index,
            kind: "FillLinearGradient",
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            color: None,
            text: None,
        },
        DrawCmd::DrawText {
            x,
            y,
            text,
            color,
            font_size,
            ..
        }
        | DrawCmd::DrawTextFont {
            x,
            y,
            text,
            color,
            font_size,
            ..
        } => DrawCmdInfo {
            index,
            kind: "DrawText",
            x: *x,
            y: *y,
            w: (text.chars().count() as f32) * (*font_size * 0.6),
            h: *font_size * 1.25,
            color: Some(*color),
            text: Some(text.clone()),
        },
        DrawCmd::DrawLine {
            x1,
            y1,
            x2,
            y2,
            color,
            line_width,
        } => {
            let min_x = x1.min(*x2);
            let min_y = y1.min(*y2);
            DrawCmdInfo {
                index,
                kind: "DrawLine",
                x: min_x,
                y: min_y,
                w: (x1 - x2).abs().max(*line_width),
                h: (y1 - y2).abs().max(*line_width),
                color: Some(*color),
                text: None,
            }
        }
        DrawCmd::PushClip { x, y, w, h, .. } => DrawCmdInfo {
            index,
            kind: "PushClip",
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            color: None,
            text: None,
        },
        DrawCmd::PopClip => DrawCmdInfo {
            index,
            kind: "PopClip",
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            color: None,
            text: None,
        },
        DrawCmd::PushOpacity { .. } => DrawCmdInfo {
            index,
            kind: "PushOpacity",
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            color: None,
            text: None,
        },
        DrawCmd::PopOpacity => DrawCmdInfo {
            index,
            kind: "PopOpacity",
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            color: None,
            text: None,
        },
        DrawCmd::BoxShadow {
            x, y, w, h, color, ..
        } => DrawCmdInfo {
            index,
            kind: "BoxShadow",
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            color: Some(*color),
            text: None,
        },
        DrawCmd::FillCircle { cx, cy, r, color } => DrawCmdInfo {
            index,
            kind: "FillCircle",
            x: *cx - *r,
            y: *cy - *r,
            w: *r * 2.0,
            h: *r * 2.0,
            color: Some(*color),
            text: None,
        },
        DrawCmd::StrokeCircle {
            cx, cy, r, color, ..
        } => DrawCmdInfo {
            index,
            kind: "StrokeCircle",
            x: *cx - *r,
            y: *cy - *r,
            w: *r * 2.0,
            h: *r * 2.0,
            color: Some(*color),
            text: None,
        },
        DrawCmd::DrawPolyline {
            points,
            fill_color,
            stroke_color,
            ..
        } => {
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (
                f32::INFINITY,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::NEG_INFINITY,
            );
            for &(px, py) in points {
                min_x = min_x.min(px);
                min_y = min_y.min(py);
                max_x = max_x.max(px);
                max_y = max_y.max(py);
            }
            let (x, y, w, h) = if min_x.is_finite() {
                (
                    min_x,
                    min_y,
                    (max_x - min_x).max(1.0),
                    (max_y - min_y).max(1.0),
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
            DrawCmdInfo {
                index,
                kind: "DrawPolyline",
                x,
                y,
                w,
                h,
                color: (*fill_color).or(*stroke_color),
                text: None,
            }
        }
        DrawCmd::DrawImage { x, y, w, h, .. } => DrawCmdInfo {
            index,
            kind: "DrawImage",
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            color: None,
            text: None,
        },
    }
}

fn summarize_event(raw: &[u8]) -> String {
    match decode_gui_event(raw) {
        Ok(GuiEvent::CloseRequested) => "CloseRequested".to_string(),
        Ok(GuiEvent::Resized {
            width,
            height,
            scale,
        }) => format!("Resized({width}x{height}@{scale:.2})"),
        Ok(GuiEvent::MouseMove { x, y, .. }) => format!("MouseMove({x:.1},{y:.1})"),
        Ok(GuiEvent::MouseDown { button, x, y, .. }) => {
            format!("MouseDown({button:?},{x:.1},{y:.1})")
        }
        Ok(GuiEvent::MouseUp { button, x, y, .. }) => format!("MouseUp({button:?},{x:.1},{y:.1})"),
        Ok(GuiEvent::Scroll { dx, dy, .. }) => format!("Scroll({dx:.1},{dy:.1})"),
        Ok(GuiEvent::KeyDown { key, .. }) => format!("KeyDown({key})"),
        Ok(GuiEvent::KeyUp { key, .. }) => format!("KeyUp({key})"),
        Ok(GuiEvent::TextInput { text }) => format!("TextInput({text})"),
        Ok(GuiEvent::FocusChanged { focused }) => format!("FocusChanged({focused})"),
        Ok(GuiEvent::RedrawRequested) => "RedrawRequested".to_string(),
        Ok(GuiEvent::FileDropped { path }) => format!("FileDropped({path})"),
        Ok(GuiEvent::MenuTriggered { id }) => format!("MenuTriggered({id})"),
        Err(_) => format!("RawEvent({} bytes)", raw.len()),
    }
}

fn push_cmd_json(out: &mut String, c: &DrawCmdInfo) {
    let _ = write!(out, "{{\"index\":{},\"kind\":", c.index);
    push_json_str(out, c.kind);
    let _ = write!(
        out,
        ",\"x\":{:.2},\"y\":{:.2},\"w\":{:.2},\"h\":{:.2},\"color\":",
        c.x, c.y, c.w, c.h
    );
    match c.color {
        Some(col) => {
            let _ = write!(out, "\"#{col:08x}\"");
        }
        None => out.push_str("null"),
    }
    out.push_str(",\"text\":");
    match &c.text {
        Some(t) => push_json_str(out, t),
        None => out.push_str("null"),
    }
    out.push('}');
}

impl DisplayInspectRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_open(&mut self, id: u64, title: String, width: u32, height: u32, scale: f32) {
        self.windows.insert(
            id,
            WindowInspectInfo {
                id,
                title,
                width,
                height,
                scale,
                closed: false,
                frame_count: 0,
                last_frame_us: 0,
                fps: 0.0,
                draw_cmds: Vec::new(),
                recent_events: VecDeque::new(),
                last_present: None,
            },
        );
    }

    pub fn record_title(&mut self, id: u64, title: &str) {
        if let Some(w) = self.windows.get_mut(&id) {
            w.title = title.to_string();
        }
    }

    pub fn record_close(&mut self, id: u64) {
        if let Some(w) = self.windows.get_mut(&id) {
            w.closed = true;
        }
    }

    pub fn record_present(&mut self, id: u64, cmds: &[DrawCmd], elapsed_us: u64) {
        let Some(w) = self.windows.get_mut(&id) else {
            return;
        };
        let now = Instant::now();
        if let Some(prev) = w.last_present {
            let dt = now.duration_since(prev).as_secs_f64();
            if dt > 0.0 {
                w.fps = 1.0 / dt;
            }
        }
        w.last_present = Some(now);
        w.frame_count = w.frame_count.saturating_add(1);
        w.last_frame_us = elapsed_us;
        let (ww, wh) = (w.width as f32, w.height as f32);
        w.draw_cmds = cmds
            .iter()
            .enumerate()
            .map(|(i, c)| cmd_to_info(i, c, ww, wh))
            .collect();
    }

    pub fn record_events(&mut self, id: u64, raw_events: &[Vec<u8>]) {
        let Some(w) = self.windows.get_mut(&id) else {
            return;
        };
        for raw in raw_events {
            w.recent_events.push_back(summarize_event(raw));
            while w.recent_events.len() > MAX_INSPECT_EVENTS {
                w.recent_events.pop_front();
            }
        }
    }

    #[must_use]
    pub fn status_json(&self) -> String {
        let mut out = String::from("{\"mode\":\"display\",\"windows\":[");
        for (i, w) in self.windows.values().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"id\":{},\"title\":", w.id);
            push_json_str(&mut out, &w.title);
            let _ = write!(
                out,
                ",\"width\":{},\"height\":{},\"scale\":{:.2},\"closed\":{},\"frame_count\":{},\"last_frame_us\":{},\"fps\":{:.2},\"draw_cmd_count\":{}}}",
                w.width,
                w.height,
                w.scale,
                w.closed,
                w.frame_count,
                w.last_frame_us,
                w.fps,
                w.draw_cmds.len()
            );
        }
        out.push_str("]}");
        out
    }

    #[must_use]
    pub fn tree_json(&self) -> String {
        let mut out = String::from("{\"windows\":[");
        for (i, w) in self.windows.values().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"id\":{},\"title\":", w.id);
            push_json_str(&mut out, &w.title);
            out.push_str(",\"commands\":[");
            for (j, c) in w.draw_cmds.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                push_cmd_json(&mut out, c);
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        out
    }

    #[must_use]
    pub fn events_json(&self) -> String {
        let mut out = String::from("{\"windows\":[");
        for (i, w) in self.windows.values().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"id\":{},\"events\":[", w.id);
            for (j, ev) in w.recent_events.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                push_json_str(&mut out, ev);
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        out
    }

    #[must_use]
    pub fn hit_json(&self, x: f32, y: f32) -> String {
        let mut out = format!("{{\"x\":{x:.2},\"y\":{y:.2},\"hits\":[");
        let mut first = true;
        for w in self.windows.values() {
            for c in w.draw_cmds.iter().rev() {
                if c.contains(x, y) {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    push_cmd_json(&mut out, c);
                }
            }
        }
        out.push_str("]}");
        out
    }
}

#[cfg(unix)]
fn parse_xy_query(query: &str) -> Option<(f32, f32)> {
    let mut x = None;
    let mut y = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "x" {
                x = v.parse::<f32>().ok();
            } else if k == "y" {
                y = v.parse::<f32>().ok();
            }
        }
    }
    Some((x?, y?))
}

#[cfg(unix)]
fn write_http(stream: &mut UnixStream, status: u16, body: &str) {
    let reason = if status == 200 {
        "OK"
    } else if status == 400 {
        "Bad Request"
    } else {
        "Not Found"
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[cfg(unix)]
fn handle_inspect_conn(registry: &Arc<Mutex<DisplayInspectRegistry>>, mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let Ok(head) = std::str::from_utf8(&buf[..n]) else {
        return;
    };
    let Some(first) = head.lines().next() else {
        return;
    };
    let mut parts = first.split_whitespace();
    let Some(method) = parts.next() else {
        return;
    };
    let Some(target) = parts.next() else {
        return;
    };
    if method != "GET" {
        write_http(&mut stream, 400, "{\"error\":\"method_not_allowed\"}");
        return;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let guard = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match path {
        "/status" => write_http(&mut stream, 200, &guard.status_json()),
        "/tree" => write_http(&mut stream, 200, &guard.tree_json()),
        "/events" => write_http(&mut stream, 200, &guard.events_json()),
        "/hit" => match parse_xy_query(query) {
            Some((x, y)) => write_http(&mut stream, 200, &guard.hit_json(x, y)),
            None => write_http(&mut stream, 400, "{\"error\":\"expected ?x=N&y=M\"}"),
        },
        _ => write_http(&mut stream, 404, "{\"error\":\"not_found\"}"),
    }
}

#[cfg(unix)]
pub struct DisplayInspectServer {
    registry: Arc<Mutex<DisplayInspectRegistry>>,
    stopping: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    socket_path: PathBuf,
}

#[cfg(unix)]
impl DisplayInspectServer {
    pub fn start(socket_path: &Path) -> Result<Self, String> {
        if socket_path.exists() {
            let _ = std::fs::remove_file(socket_path);
        }
        let listener = UnixListener::bind(socket_path).map_err(|e| {
            format!(
                "could not bind --inspect-socket {}: {e}",
                socket_path.display()
            )
        })?;
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |e| {
                let _ = std::fs::remove_file(socket_path);
                format!(
                    "could not chmod --inspect-socket {}: {e}",
                    socket_path.display()
                )
            },
        )?;
        let _ = listener.set_nonblocking(true);
        let registry = Arc::new(Mutex::new(DisplayInspectRegistry::new()));
        let stopping = Arc::new(AtomicBool::new(false));
        let reg_bg = Arc::clone(&registry);
        let stop_bg = Arc::clone(&stopping);
        let path_owned = socket_path.to_path_buf();
        let handle = std::thread::Builder::new()
            .name("mo-display-inspect".to_string())
            .stack_size(1 << 20)
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => handle_inspect_conn(&reg_bg, stream),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
                drop(listener);
                let _ = std::fs::remove_file(&path_owned);
            })
            .map_err(|e| format!("could not spawn display inspector thread: {e}"))?;
        Ok(Self {
            registry,
            stopping,
            handle: Some(handle),
            socket_path: socket_path.to_path_buf(),
        })
    }

    #[must_use]
    pub fn registry(&self) -> Arc<Mutex<DisplayInspectRegistry>> {
        Arc::clone(&self.registry)
    }
}

#[cfg(unix)]
impl Drop for DisplayInspectServer {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use crate::{
        DisplayInspectServer, DisplayManager, DrawCmd, GuiEvent, encode_draw_cmds, encode_gui_event,
    };

    fn unix_get(
        socket: &std::path::Path,
        path: &str,
    ) -> Result<(u16, String), Box<dyn std::error::Error>> {
        let mut stream = UnixStream::connect(socket)?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes())?;
        let _ = stream.flush();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp)?;
        let sep = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("missing separator")?;
        let head = std::str::from_utf8(&resp[..sep])?;
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .ok_or("missing status")?
            .parse()?;
        Ok((status, String::from_utf8(resp[sep + 4..].to_vec())?))
    }

    #[test]
    fn display_inspect_socket_reports_draw_tree_events_and_hit_test()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mo-gui-inspect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let sock = dir.join("display.sock");
        let server = DisplayInspectServer::start(&sock)?;

        let mode = std::fs::metadata(&sock)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut mgr = DisplayManager::new();
        mgr.set_inspector(server.registry());

        let ev = encode_gui_event(&GuiEvent::MouseMove {
            x: 25.0,
            y: 35.0,
            mods: crate::KeyModifiers::default(),
        });
        let win = mgr.open_window(true, "Demo".to_string(), 400, 300, 100, 100, true, vec![ev])?;

        let stream = encode_draw_cmds(&[
            DrawCmd::Clear { color: 0xff11_2233 },
            DrawCmd::FillRect {
                x: 10.0,
                y: 20.0,
                w: 100.0,
                h: 50.0,
                color: 0xff44_5566,
                radius: 0.0,
            },
            DrawCmd::DrawText {
                x: 15.0,
                y: 30.0,
                text: "Hello".to_string(),
                color: 0xffff_ffff,
                font_size: 16.0,
                bold: false,
                italic: false,
                monospace: false,
                underline: false,
            },
        ]);
        mgr.present(win, &stream)?;
        let _ = mgr.poll_events(win, Duration::from_millis(1))?;

        let (st, status) = unix_get(&sock, "/status")?;
        assert_eq!(st, 200);
        assert!(status.contains("\"mode\":\"display\""), "{status}");
        assert!(status.contains("\"frame_count\":1"), "{status}");
        assert!(status.contains("\"draw_cmd_count\":3"), "{status}");

        let (st, tree) = unix_get(&sock, "/tree")?;
        assert_eq!(st, 200);
        assert!(tree.contains("\"kind\":\"FillRect\""), "{tree}");
        assert!(tree.contains("\"text\":\"Hello\""), "{tree}");

        let (st, evs) = unix_get(&sock, "/events")?;
        assert_eq!(st, 200);
        assert!(evs.contains("MouseMove(25.0,35.0)"), "{evs}");

        let (st, hit) = unix_get(&sock, "/hit?x=25&y=35")?;
        assert_eq!(st, 200);
        let text_pos = hit.find("\"kind\":\"DrawText\"").ok_or("DrawText hit")?;
        let rect_pos = hit.find("\"kind\":\"FillRect\"").ok_or("FillRect hit")?;
        let clear_pos = hit.find("\"kind\":\"Clear\"").ok_or("Clear hit")?;
        assert!(text_pos < rect_pos && rect_pos < clear_pos, "{hit}");

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
