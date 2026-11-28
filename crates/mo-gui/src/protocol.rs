use std::fmt;

use thiserror::Error;

/// Maximum encoded draw stream payload accepted per frame (16 MiB, matching `MO_LIMIT_DRAW_STREAM_BYTES`).
pub const MAX_DRAW_STREAM_BYTES: usize = 16 << 20;

/// Maximum logical or image pixel dimension accepted by the renderer (matching `MO_LIMIT_WINDOW_DIM`).
pub const MAX_WINDOW_DIM: u32 = 8192;

/// Maximum number of draw commands per frame stream.
pub const MAX_DRAW_COMMANDS: usize = 262_144;

/// Maximum points in a single polyline command.
pub const MAX_POLYLINE_POINTS: usize = 65_536;

/// Magic header for binary draw streams.
pub const DRAW_STREAM_MAGIC: [u8; 4] = *b"MODR";

/// Protocol version for binary draw streams.
pub const DRAW_STREAM_VERSION: u16 = 1;

/// Magic header for binary menu bar streams.
pub const MENU_STREAM_MAGIC: [u8; 4] = *b"MOMN";

/// Maximum top-level menus in a single menu bar stream.
pub const MAX_MENUS: usize = 64;

/// Maximum items per menu.
pub const MAX_MENU_ITEMS: usize = 256;

const FX_SCALE: f64 = 65536.0;

/// Errors returned by the GUI protocol decoder, renderer, or window backend.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GuiError {
    #[error("invalid_draw_stream: {0}")]
    InvalidDrawStream(String),
    #[error("invalid_event: {0}")]
    InvalidEvent(String),
    #[error("headless_build: {0}")]
    HeadlessBuild(String),
    #[error("window_failed: {0}")]
    WindowFailed(String),
    #[error("closed: window has been closed")]
    Closed,
    #[error("clipboard_failed: {0}")]
    ClipboardFailed(String),
    #[error("render_failed: {0}")]
    RenderFailed(String),
}

/// Pointer cursor kind (`0..=9` over the host boundary).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CursorKind {
    #[default]
    Default = 0,
    Pointer = 1,
    Text = 2,
    Wait = 3,
    Crosshair = 4,
    NotAllowed = 5,
    Grab = 6,
    Grabbing = 7,
    EwResize = 8,
    NsResize = 9,
}

impl CursorKind {
    /// Decodes a cursor integer code from Mo (`Display.set_cursor_raw`).
    pub fn from_i64(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::Default),
            1 => Some(Self::Pointer),
            2 => Some(Self::Text),
            3 => Some(Self::Wait),
            4 => Some(Self::Crosshair),
            5 => Some(Self::NotAllowed),
            6 => Some(Self::Grab),
            7 => Some(Self::Grabbing),
            8 => Some(Self::EwResize),
            9 => Some(Self::NsResize),
            _ => None,
        }
    }
}

/// Color stop in a linear gradient.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    pub pos: f32,
    pub color: u32,
}

/// Decoded 2D drawing command in a `MODR` v1 stream.
#[derive(Debug, Clone, PartialEq)]
pub enum DrawCmd {
    Clear {
        color: u32,
    },
    FillRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: u32,
        radius: f32,
    },
    StrokeRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: u32,
        line_width: f32,
        radius: f32,
    },
    FillLinearGradient {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        angle_deg: f32,
        stops: Vec<GradientStop>,
    },
    DrawText {
        x: f32,
        y: f32,
        text: String,
        color: u32,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
        underline: bool,
    },
    DrawLine {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        color: u32,
        line_width: f32,
    },
    PushClip {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
    },
    PopClip,
    PushOpacity {
        alpha: f32,
    },
    PopOpacity,
    BoxShadow {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        dx: f32,
        dy: f32,
        blur: f32,
        color: u32,
    },
    FillCircle {
        cx: f32,
        cy: f32,
        r: f32,
        color: u32,
    },
    StrokeCircle {
        cx: f32,
        cy: f32,
        r: f32,
        color: u32,
        line_width: f32,
    },
    DrawPolyline {
        points: Vec<(f32, f32)>,
        fill_color: Option<u32>,
        stroke_color: Option<u32>,
        line_width: f32,
        closed: bool,
    },
    DrawImage {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        img_w: u32,
        img_h: u32,
        rgba: Vec<u8>,
    },
    DrawTextFont {
        x: f32,
        y: f32,
        text: String,
        font_family: String,
        color: u32,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
        underline: bool,
    },
}

/// One item inside a top-level application menu bar dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItemSpec {
    pub id: String,
    pub label: String,
    pub shortcut: String,
    pub enabled: bool,
    pub separator: bool,
}

/// One top-level menu in an application menu bar (`MOMN` stream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuSpec {
    pub label: String,
    pub items: Vec<MenuItemSpec>,
}

/// Active keyboard modifier state bitmask (`1=shift, 2=ctrl, 4=alt, 8=meta`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeyModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl KeyModifiers {
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        (if self.shift { 1 } else { 0 })
            | (if self.ctrl { 2 } else { 0 })
            | (if self.alt { 4 } else { 0 })
            | (if self.meta { 8 } else { 0 })
    }

    #[must_use]
    pub const fn from_byte(b: u8) -> Self {
        Self {
            shift: (b & 1) != 0,
            ctrl: (b & 2) != 0,
            alt: (b & 4) != 0,
            meta: (b & 8) != 0,
        }
    }
}

/// Pointer button identifier (`0=Left, 1=Right, 2=Middle, 3=Other`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Other = 3,
}

impl MouseButton {
    #[must_use]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::Other),
            _ => None,
        }
    }
}

/// Normalized window input/lifecycle event sent between host and Mo.
#[derive(Debug, Clone, PartialEq)]
pub enum GuiEvent {
    CloseRequested,
    Resized {
        width: u32,
        height: u32,
        scale: f32,
    },
    RedrawRequested,
    FocusChanged {
        focused: bool,
    },
    MouseMove {
        x: f32,
        y: f32,
        mods: KeyModifiers,
    },
    MouseDown {
        x: f32,
        y: f32,
        button: MouseButton,
        mods: KeyModifiers,
    },
    MouseUp {
        x: f32,
        y: f32,
        button: MouseButton,
        mods: KeyModifiers,
    },
    Scroll {
        dx: f32,
        dy: f32,
        mods: KeyModifiers,
    },
    KeyDown {
        key: String,
        mods: KeyModifiers,
        repeat: bool,
    },
    KeyUp {
        key: String,
        mods: KeyModifiers,
    },
    TextInput {
        text: String,
    },
    FileDropped {
        path: String,
    },
    MenuTriggered {
        id: String,
    },
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize, ctx: &str) -> Result<&'a [u8], GuiError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| GuiError::InvalidDrawStream(format!("{ctx}: offset overflow")))?;
        if end > self.data.len() {
            return Err(GuiError::InvalidDrawStream(format!(
                "{ctx}: unexpected end of stream at byte {}",
                self.pos
            )));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self, ctx: &str) -> Result<u8, GuiError> {
        Ok(self.take(1, ctx)?[0])
    }

    fn bool(&mut self, ctx: &str) -> Result<bool, GuiError> {
        Ok(self.u8(ctx)? != 0)
    }

    fn u16_be(&mut self, ctx: &str) -> Result<u16, GuiError> {
        let b = self.take(2, ctx)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32_be(&mut self, ctx: &str) -> Result<u32, GuiError> {
        let b = self.take(4, ctx)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i64_be(&mut self, ctx: &str) -> Result<i64, GuiError> {
        let b = self.take(8, ctx)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn fx(&mut self, ctx: &str) -> Result<f32, GuiError> {
        let raw = self.i64_be(ctx)?;
        let val = (raw as f64 / FX_SCALE) as f32;
        if !val.is_finite() {
            return Err(GuiError::InvalidDrawStream(format!(
                "{ctx}: non-finite fixed-point scalar"
            )));
        }
        Ok(val)
    }

    fn opt_u32_be(&mut self, ctx: &str) -> Result<Option<u32>, GuiError> {
        let present = self.bool(ctx)?;
        let val = self.u32_be(ctx)?;
        Ok(if present { Some(val) } else { None })
    }

    fn utf8_str(&mut self, ctx: &str, max_bytes: usize) -> Result<String, GuiError> {
        let len = self.u32_be(ctx)? as usize;
        if len > max_bytes {
            return Err(GuiError::InvalidDrawStream(format!(
                "{ctx}: string length {len} exceeds bound {max_bytes}"
            )));
        }
        let bytes = self.take(len, ctx)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|e| GuiError::InvalidDrawStream(format!("{ctx}: invalid UTF-8: {e}")))
    }
}

/// Decodes a `MODR` v1 binary draw stream emitted by Mo (`Display.encode_draw_cmds`).
pub fn decode_draw_stream(stream: &[u8]) -> Result<Vec<DrawCmd>, GuiError> {
    if stream.len() > MAX_DRAW_STREAM_BYTES {
        return Err(GuiError::InvalidDrawStream(format!(
            "stream size {} exceeds limit {MAX_DRAW_STREAM_BYTES}",
            stream.len()
        )));
    }
    let mut c = Cursor::new(stream);
    let magic = c.take(4, "magic")?;
    if magic != DRAW_STREAM_MAGIC {
        return Err(GuiError::InvalidDrawStream(
            "missing MODR header magic".to_string(),
        ));
    }
    let version = c.u16_be("version")?;
    if version != DRAW_STREAM_VERSION {
        return Err(GuiError::InvalidDrawStream(format!(
            "unsupported MODR version {version}"
        )));
    }
    let count = c.u32_be("count")? as usize;
    if count > MAX_DRAW_COMMANDS {
        return Err(GuiError::InvalidDrawStream(format!(
            "command count {count} exceeds limit {MAX_DRAW_COMMANDS}"
        )));
    }
    let mut cmds = Vec::with_capacity(count.min(4096));
    for idx in 0..count {
        let tag = c.u8("cmd_tag")?;
        let cmd = decode_single_cmd(&mut c, tag, idx)?;
        cmds.push(cmd);
    }
    if c.pos != stream.len() {
        return Err(GuiError::InvalidDrawStream(format!(
            "trailing {} unconsumed bytes in draw stream",
            stream.len() - c.pos
        )));
    }
    Ok(cmds)
}

fn decode_single_cmd(c: &mut Cursor<'_>, tag: u8, idx: usize) -> Result<DrawCmd, GuiError> {
    match tag {
        1 => Ok(DrawCmd::Clear {
            color: c.u32_be("clear.color")?,
        }),
        2 => Ok(DrawCmd::FillRect {
            x: c.fx("fill_rect.x")?,
            y: c.fx("fill_rect.y")?,
            w: c.fx("fill_rect.w")?,
            h: c.fx("fill_rect.h")?,
            color: c.u32_be("fill_rect.color")?,
            radius: c.fx("fill_rect.radius")?,
        }),
        3 => Ok(DrawCmd::StrokeRect {
            x: c.fx("stroke_rect.x")?,
            y: c.fx("stroke_rect.y")?,
            w: c.fx("stroke_rect.w")?,
            h: c.fx("stroke_rect.h")?,
            color: c.u32_be("stroke_rect.color")?,
            line_width: c.fx("stroke_rect.line_width")?,
            radius: c.fx("stroke_rect.radius")?,
        }),
        4 => {
            let x = c.fx("grad.x")?;
            let y = c.fx("grad.y")?;
            let w = c.fx("grad.w")?;
            let h = c.fx("grad.h")?;
            let radius = c.fx("grad.radius")?;
            let angle_deg = c.fx("grad.angle_deg")?;
            let stop_count = usize::from(c.u16_be("grad.stop_count")?);
            if stop_count > 256 {
                return Err(GuiError::InvalidDrawStream(format!(
                    "cmd {idx}: gradient has too many stops ({stop_count})"
                )));
            }
            let mut stops = Vec::with_capacity(stop_count);
            for _ in 0..stop_count {
                stops.push(GradientStop {
                    pos: c.fx("grad.stop.pos")?,
                    color: c.u32_be("grad.stop.color")?,
                });
            }
            Ok(DrawCmd::FillLinearGradient {
                x,
                y,
                w,
                h,
                radius,
                angle_deg,
                stops,
            })
        }
        5 => Ok(DrawCmd::DrawText {
            x: c.fx("text.x")?,
            y: c.fx("text.y")?,
            text: c.utf8_str("text.body", 1 << 20)?,
            color: c.u32_be("text.color")?,
            font_size: c.fx("text.font_size")?,
            bold: c.bool("text.bold")?,
            italic: c.bool("text.italic")?,
            monospace: c.bool("text.mono")?,
            underline: c.bool("text.underline")?,
        }),
        6 => Ok(DrawCmd::DrawLine {
            x1: c.fx("line.x1")?,
            y1: c.fx("line.y1")?,
            x2: c.fx("line.x2")?,
            y2: c.fx("line.y2")?,
            color: c.u32_be("line.color")?,
            line_width: c.fx("line.line_width")?,
        }),
        7 => Ok(DrawCmd::PushClip {
            x: c.fx("clip.x")?,
            y: c.fx("clip.y")?,
            w: c.fx("clip.w")?,
            h: c.fx("clip.h")?,
            radius: c.fx("clip.radius")?,
        }),
        8 => Ok(DrawCmd::PopClip),
        9 => Ok(DrawCmd::PushOpacity {
            alpha: c.fx("opacity.alpha")?,
        }),
        10 => Ok(DrawCmd::PopOpacity),
        11 => Ok(DrawCmd::BoxShadow {
            x: c.fx("shadow.x")?,
            y: c.fx("shadow.y")?,
            w: c.fx("shadow.w")?,
            h: c.fx("shadow.h")?,
            radius: c.fx("shadow.radius")?,
            dx: c.fx("shadow.dx")?,
            dy: c.fx("shadow.dy")?,
            blur: c.fx("shadow.blur")?,
            color: c.u32_be("shadow.color")?,
        }),
        12 => Ok(DrawCmd::FillCircle {
            cx: c.fx("fill_circle.cx")?,
            cy: c.fx("fill_circle.cy")?,
            r: c.fx("fill_circle.r")?,
            color: c.u32_be("fill_circle.color")?,
        }),
        13 => Ok(DrawCmd::StrokeCircle {
            cx: c.fx("stroke_circle.cx")?,
            cy: c.fx("stroke_circle.cy")?,
            r: c.fx("stroke_circle.r")?,
            color: c.u32_be("stroke_circle.color")?,
            line_width: c.fx("stroke_circle.line_width")?,
        }),
        14 => {
            let pt_count = c.u32_be("poly.pt_count")? as usize;
            if pt_count > MAX_POLYLINE_POINTS {
                return Err(GuiError::InvalidDrawStream(format!(
                    "cmd {idx}: polyline point count {pt_count} exceeds limit"
                )));
            }
            let mut points = Vec::with_capacity(pt_count.min(1024));
            for _ in 0..pt_count {
                let px = c.fx("poly.px")?;
                let py = c.fx("poly.py")?;
                points.push((px, py));
            }
            let fill_color = c.opt_u32_be("poly.fill_color")?;
            let stroke_color = c.opt_u32_be("poly.stroke_color")?;
            let line_width = c.fx("poly.line_width")?;
            let closed = c.bool("poly.closed")?;
            Ok(DrawCmd::DrawPolyline {
                points,
                fill_color,
                stroke_color,
                line_width,
                closed,
            })
        }
        15 => {
            let x = c.fx("image.x")?;
            let y = c.fx("image.y")?;
            let w = c.fx("image.w")?;
            let h = c.fx("image.h")?;
            let img_w = c.u32_be("image.img_w")?;
            let img_h = c.u32_be("image.img_h")?;
            if img_w == 0 || img_h == 0 || img_w > MAX_WINDOW_DIM || img_h > MAX_WINDOW_DIM {
                return Err(GuiError::InvalidDrawStream(format!(
                    "cmd {idx}: invalid image dimensions {img_w}x{img_h}"
                )));
            }
            let rgba_len = c.u32_be("image.rgba_len")? as usize;
            let expected = (img_w as usize)
                .checked_mul(img_h as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| {
                    GuiError::InvalidDrawStream(format!("cmd {idx}: image byte length overflow"))
                })?;
            if rgba_len != expected {
                return Err(GuiError::InvalidDrawStream(format!(
                    "cmd {idx}: image rgba_len {rgba_len} does not match {img_w}x{img_h}x4 ({expected})"
                )));
            }
            let rgba = c.take(rgba_len, "image.rgba")?.to_vec();
            Ok(DrawCmd::DrawImage {
                x,
                y,
                w,
                h,
                img_w,
                img_h,
                rgba,
            })
        }
        16 => Ok(DrawCmd::DrawTextFont {
            x: c.fx("text_font.x")?,
            y: c.fx("text_font.y")?,
            text: c.utf8_str("text_font.body", 1 << 20)?,
            font_family: c.utf8_str("text_font.family", 256)?,
            color: c.u32_be("text_font.color")?,
            font_size: c.fx("text_font.font_size")?,
            bold: c.bool("text_font.bold")?,
            italic: c.bool("text_font.italic")?,
            monospace: c.bool("text_font.mono")?,
            underline: c.bool("text_font.underline")?,
        }),
        other => Err(GuiError::InvalidDrawStream(format!(
            "cmd {idx}: unknown draw command tag {other}"
        ))),
    }
}

fn push_fx(out: &mut Vec<u8>, v: f32) {
    let raw = (f64::from(v) * FX_SCALE).round() as i64;
    out.extend_from_slice(&raw.to_be_bytes());
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Encodes a `GuiEvent` into the binary wire format read by `Display.decode_event` in `lib/display.mo`.
#[must_use]
pub fn encode_gui_event(ev: &GuiEvent) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    match ev {
        GuiEvent::CloseRequested => out.push(1),
        GuiEvent::Resized {
            width,
            height,
            scale,
        } => {
            out.push(2);
            out.extend_from_slice(&i64::from(*width).to_be_bytes());
            out.extend_from_slice(&i64::from(*height).to_be_bytes());
            push_fx(&mut out, *scale);
        }
        GuiEvent::RedrawRequested => out.push(3),
        GuiEvent::FocusChanged { focused } => {
            out.push(4);
            out.push(u8::from(*focused));
        }
        GuiEvent::MouseMove { x, y, mods } => {
            out.push(5);
            push_fx(&mut out, *x);
            push_fx(&mut out, *y);
            out.push(mods.to_byte());
        }
        GuiEvent::MouseDown { x, y, button, mods } => {
            out.push(6);
            push_fx(&mut out, *x);
            push_fx(&mut out, *y);
            out.push(*button as u8);
            out.push(mods.to_byte());
        }
        GuiEvent::MouseUp { x, y, button, mods } => {
            out.push(7);
            push_fx(&mut out, *x);
            push_fx(&mut out, *y);
            out.push(*button as u8);
            out.push(mods.to_byte());
        }
        GuiEvent::Scroll { dx, dy, mods } => {
            out.push(8);
            push_fx(&mut out, *dx);
            push_fx(&mut out, *dy);
            out.push(mods.to_byte());
        }
        GuiEvent::KeyDown { key, mods, repeat } => {
            out.push(9);
            push_str(&mut out, key);
            out.push(mods.to_byte());
            out.push(u8::from(*repeat));
        }
        GuiEvent::KeyUp { key, mods } => {
            out.push(10);
            push_str(&mut out, key);
            out.push(mods.to_byte());
        }
        GuiEvent::TextInput { text } => {
            out.push(11);
            push_str(&mut out, text);
        }
        GuiEvent::FileDropped { path } => {
            out.push(12);
            push_str(&mut out, path);
        }
        GuiEvent::MenuTriggered { id } => {
            out.push(13);
            push_str(&mut out, id);
        }
    }
    out
}

/// Decodes a binary `GuiEvent` record (used by `backend_fake` to inspect queued fake events).
pub fn decode_gui_event(bytes: &[u8]) -> Result<GuiEvent, GuiError> {
    let mut c = Cursor::new(bytes);
    let tag = c
        .u8("event.tag")
        .map_err(|e| GuiError::InvalidEvent(e.to_string()))?;
    let map_err = |e: GuiError| GuiError::InvalidEvent(e.to_string());
    let ev = match tag {
        1 => GuiEvent::CloseRequested,
        2 => {
            let w_raw = c.i64_be("event.resized.w").map_err(map_err)?;
            let h_raw = c.i64_be("event.resized.h").map_err(map_err)?;
            let scale = c.fx("event.resized.scale").map_err(map_err)?;
            let width = u32::try_from(w_raw)
                .ok()
                .filter(|&v| v > 0 && v <= MAX_WINDOW_DIM)
                .ok_or_else(|| GuiError::InvalidEvent(format!("invalid resized width {w_raw}")))?;
            let height = u32::try_from(h_raw)
                .ok()
                .filter(|&v| v > 0 && v <= MAX_WINDOW_DIM)
                .ok_or_else(|| GuiError::InvalidEvent(format!("invalid resized height {h_raw}")))?;
            GuiEvent::Resized {
                width,
                height,
                scale: if scale > 0.0 { scale } else { 1.0 },
            }
        }
        3 => GuiEvent::RedrawRequested,
        4 => GuiEvent::FocusChanged {
            focused: c.bool("event.focus.focused").map_err(map_err)?,
        },
        5 => GuiEvent::MouseMove {
            x: c.fx("event.mouse_move.x").map_err(map_err)?,
            y: c.fx("event.mouse_move.y").map_err(map_err)?,
            mods: KeyModifiers::from_byte(c.u8("event.mouse_move.mods").map_err(map_err)?),
        },
        6 | 7 => {
            let x = c.fx("event.mouse.x").map_err(map_err)?;
            let y = c.fx("event.mouse.y").map_err(map_err)?;
            let b_raw = c.u8("event.mouse.button").map_err(map_err)?;
            let button = MouseButton::from_byte(b_raw)
                .ok_or_else(|| GuiError::InvalidEvent(format!("invalid mouse button {b_raw}")))?;
            let mods = KeyModifiers::from_byte(c.u8("event.mouse.mods").map_err(map_err)?);
            if tag == 6 {
                GuiEvent::MouseDown { x, y, button, mods }
            } else {
                GuiEvent::MouseUp { x, y, button, mods }
            }
        }
        8 => GuiEvent::Scroll {
            dx: c.fx("event.scroll.dx").map_err(map_err)?,
            dy: c.fx("event.scroll.dy").map_err(map_err)?,
            mods: KeyModifiers::from_byte(c.u8("event.scroll.mods").map_err(map_err)?),
        },
        9 => GuiEvent::KeyDown {
            key: c.utf8_str("event.key_down.key", 4096).map_err(map_err)?,
            mods: KeyModifiers::from_byte(c.u8("event.key_down.mods").map_err(map_err)?),
            repeat: c.bool("event.key_down.repeat").map_err(map_err)?,
        },
        10 => GuiEvent::KeyUp {
            key: c.utf8_str("event.key_up.key", 4096).map_err(map_err)?,
            mods: KeyModifiers::from_byte(c.u8("event.key_up.mods").map_err(map_err)?),
        },
        11 => GuiEvent::TextInput {
            text: c
                .utf8_str("event.text_input.text", 65_536)
                .map_err(map_err)?,
        },
        12 => GuiEvent::FileDropped {
            path: c
                .utf8_str("event.file_dropped.path", 4096)
                .map_err(map_err)?,
        },
        13 => GuiEvent::MenuTriggered {
            id: c.utf8_str("event.menu.id", 512).map_err(map_err)?,
        },
        other => {
            return Err(GuiError::InvalidEvent(format!("unknown event tag {other}")));
        }
    };
    if c.pos != bytes.len() {
        return Err(GuiError::InvalidEvent(format!(
            "trailing {} bytes in event record",
            bytes.len() - c.pos
        )));
    }
    Ok(ev)
}

/// Encodes a slice of `DrawCmd` into a `MODR` v1 stream (used by protocol round-trip and renderer tests).
#[must_use]
pub fn encode_draw_cmds(cmds: &[DrawCmd]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + cmds.len() * 24);
    out.extend_from_slice(&DRAW_STREAM_MAGIC);
    out.extend_from_slice(&DRAW_STREAM_VERSION.to_be_bytes());
    out.extend_from_slice(&(cmds.len() as u32).to_be_bytes());
    for cmd in cmds {
        match cmd {
            DrawCmd::Clear { color } => {
                out.push(1);
                out.extend_from_slice(&color.to_be_bytes());
            }
            DrawCmd::FillRect {
                x,
                y,
                w,
                h,
                color,
                radius,
            } => {
                out.push(2);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_fx(&mut out, *w);
                push_fx(&mut out, *h);
                out.extend_from_slice(&color.to_be_bytes());
                push_fx(&mut out, *radius);
            }
            DrawCmd::StrokeRect {
                x,
                y,
                w,
                h,
                color,
                line_width,
                radius,
            } => {
                out.push(3);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_fx(&mut out, *w);
                push_fx(&mut out, *h);
                out.extend_from_slice(&color.to_be_bytes());
                push_fx(&mut out, *line_width);
                push_fx(&mut out, *radius);
            }
            DrawCmd::FillLinearGradient {
                x,
                y,
                w,
                h,
                radius,
                angle_deg,
                stops,
            } => {
                out.push(4);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_fx(&mut out, *w);
                push_fx(&mut out, *h);
                push_fx(&mut out, *radius);
                push_fx(&mut out, *angle_deg);
                out.extend_from_slice(&(stops.len() as u16).to_be_bytes());
                for stop in stops {
                    push_fx(&mut out, stop.pos);
                    out.extend_from_slice(&stop.color.to_be_bytes());
                }
            }
            DrawCmd::DrawText {
                x,
                y,
                text,
                color,
                font_size,
                bold,
                italic,
                monospace,
                underline,
            } => {
                out.push(5);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_str(&mut out, text);
                out.extend_from_slice(&color.to_be_bytes());
                push_fx(&mut out, *font_size);
                out.push(u8::from(*bold));
                out.push(u8::from(*italic));
                out.push(u8::from(*monospace));
                out.push(u8::from(*underline));
            }
            DrawCmd::DrawLine {
                x1,
                y1,
                x2,
                y2,
                color,
                line_width,
            } => {
                out.push(6);
                push_fx(&mut out, *x1);
                push_fx(&mut out, *y1);
                push_fx(&mut out, *x2);
                push_fx(&mut out, *y2);
                out.extend_from_slice(&color.to_be_bytes());
                push_fx(&mut out, *line_width);
            }
            DrawCmd::PushClip { x, y, w, h, radius } => {
                out.push(7);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_fx(&mut out, *w);
                push_fx(&mut out, *h);
                push_fx(&mut out, *radius);
            }
            DrawCmd::PopClip => out.push(8),
            DrawCmd::PushOpacity { alpha } => {
                out.push(9);
                push_fx(&mut out, *alpha);
            }
            DrawCmd::PopOpacity => out.push(10),
            DrawCmd::BoxShadow {
                x,
                y,
                w,
                h,
                radius,
                dx,
                dy,
                blur,
                color,
            } => {
                out.push(11);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_fx(&mut out, *w);
                push_fx(&mut out, *h);
                push_fx(&mut out, *radius);
                push_fx(&mut out, *dx);
                push_fx(&mut out, *dy);
                push_fx(&mut out, *blur);
                out.extend_from_slice(&color.to_be_bytes());
            }
            DrawCmd::FillCircle { cx, cy, r, color } => {
                out.push(12);
                push_fx(&mut out, *cx);
                push_fx(&mut out, *cy);
                push_fx(&mut out, *r);
                out.extend_from_slice(&color.to_be_bytes());
            }
            DrawCmd::StrokeCircle {
                cx,
                cy,
                r,
                color,
                line_width,
            } => {
                out.push(13);
                push_fx(&mut out, *cx);
                push_fx(&mut out, *cy);
                push_fx(&mut out, *r);
                out.extend_from_slice(&color.to_be_bytes());
                push_fx(&mut out, *line_width);
            }
            DrawCmd::DrawPolyline {
                points,
                fill_color,
                stroke_color,
                line_width,
                closed,
            } => {
                out.push(14);
                out.extend_from_slice(&(points.len() as u32).to_be_bytes());
                for &(px, py) in points {
                    push_fx(&mut out, px);
                    push_fx(&mut out, py);
                }
                match fill_color {
                    Some(c) => {
                        out.push(1);
                        out.extend_from_slice(&c.to_be_bytes());
                    }
                    None => {
                        out.push(0);
                        out.extend_from_slice(&0u32.to_be_bytes());
                    }
                }
                match stroke_color {
                    Some(c) => {
                        out.push(1);
                        out.extend_from_slice(&c.to_be_bytes());
                    }
                    None => {
                        out.push(0);
                        out.extend_from_slice(&0u32.to_be_bytes());
                    }
                }
                push_fx(&mut out, *line_width);
                out.push(u8::from(*closed));
            }
            DrawCmd::DrawImage {
                x,
                y,
                w,
                h,
                img_w,
                img_h,
                rgba,
            } => {
                out.push(15);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_fx(&mut out, *w);
                push_fx(&mut out, *h);
                out.extend_from_slice(&img_w.to_be_bytes());
                out.extend_from_slice(&img_h.to_be_bytes());
                out.extend_from_slice(&(rgba.len() as u32).to_be_bytes());
                out.extend_from_slice(rgba);
            }
            DrawCmd::DrawTextFont {
                x,
                y,
                text,
                font_family,
                color,
                font_size,
                bold,
                italic,
                monospace,
                underline,
            } => {
                out.push(16);
                push_fx(&mut out, *x);
                push_fx(&mut out, *y);
                push_str(&mut out, text);
                push_str(&mut out, font_family);
                out.extend_from_slice(&color.to_be_bytes());
                push_fx(&mut out, *font_size);
                out.push(u8::from(*bold));
                out.push(u8::from(*italic));
                out.push(u8::from(*monospace));
                out.push(u8::from(*underline));
            }
        }
    }
    out
}

/// Encodes a list of application menus into a `MOMN` binary stream.
pub fn encode_menu_stream(menus: &[MenuSpec]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + menus.len() * 64);
    out.extend_from_slice(&MENU_STREAM_MAGIC);
    out.extend_from_slice(&(menus.len() as u32).to_be_bytes());
    for menu in menus {
        push_str(&mut out, &menu.label);
        out.extend_from_slice(&(menu.items.len() as u32).to_be_bytes());
        for item in &menu.items {
            push_str(&mut out, &item.id);
            push_str(&mut out, &item.label);
            push_str(&mut out, &item.shortcut);
            let flags = u8::from(item.enabled) | (u8::from(item.separator) << 1);
            out.push(flags);
        }
    }
    out
}

/// Decodes a `MOMN` binary menu stream from Mo.
pub fn decode_menu_stream(bytes: &[u8]) -> Result<Vec<MenuSpec>, GuiError> {
    let map_err = |e: GuiError| GuiError::InvalidDrawStream(e.to_string());
    if bytes.len() < 8 {
        return Err(GuiError::InvalidDrawStream(
            "truncated menu stream header".to_string(),
        ));
    }
    if bytes[..4] != MENU_STREAM_MAGIC {
        return Err(GuiError::InvalidDrawStream(
            "bad menu stream magic (expected MOMN)".to_string(),
        ));
    }
    let mut c = Cursor::new(&bytes[4..]);
    let menu_count = c.u32_be("menu.count").map_err(map_err)? as usize;
    if menu_count > MAX_MENUS {
        return Err(GuiError::InvalidDrawStream(format!(
            "menu count {menu_count} exceeds maximum {MAX_MENUS}"
        )));
    }
    let mut menus = Vec::with_capacity(menu_count);
    for _ in 0..menu_count {
        let label = c.utf8_str("menu.label", 256).map_err(map_err)?;
        let item_count = c.u32_be("menu.item_count").map_err(map_err)? as usize;
        if item_count > MAX_MENU_ITEMS {
            return Err(GuiError::InvalidDrawStream(format!(
                "menu item count {item_count} exceeds maximum {MAX_MENU_ITEMS}"
            )));
        }
        let mut items = Vec::with_capacity(item_count);
        for _ in 0..item_count {
            let id = c.utf8_str("menu.item.id", 256).map_err(map_err)?;
            let item_label = c.utf8_str("menu.item.label", 512).map_err(map_err)?;
            let shortcut = c.utf8_str("menu.item.shortcut", 128).map_err(map_err)?;
            let flags = c.u8("menu.item.flags").map_err(map_err)?;
            items.push(MenuItemSpec {
                id,
                label: item_label,
                shortcut,
                enabled: (flags & 1) != 0,
                separator: (flags & 2) != 0,
            });
        }
        menus.push(MenuSpec { label, items });
    }
    if c.pos != bytes.len() - 4 {
        return Err(GuiError::InvalidDrawStream(format!(
            "trailing {} bytes in menu stream",
            (bytes.len() - 4) - c.pos
        )));
    }
    Ok(menus)
}

fn parse_shortcut_combo(shortcut: &str) -> Option<(bool, bool, bool, bool, &str)> {
    let trimmed = shortcut.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            if i == start && i + 1 == bytes.len() {
                break;
            }
            if i > start {
                parts.push(&trimmed[start..i]);
                start = i + 1;
            } else {
                break;
            }
        }
        i += 1;
    }
    if start < trimmed.len() {
        parts.push(&trimmed[start..]);
    } else if trimmed.ends_with("++") || trimmed == "+" {
        parts.push("+");
    }
    if parts.is_empty() {
        return None;
    }
    let key_part = parts.pop()?.trim();
    if key_part.is_empty() {
        return None;
    }
    let mut want_shift = false;
    let mut want_ctrl = false;
    let mut want_alt = false;
    let mut want_meta = false;
    for m in parts {
        match m.trim().to_ascii_lowercase().as_str() {
            "shift" => want_shift = true,
            "ctrl" | "control" => want_ctrl = true,
            "alt" | "opt" | "option" => want_alt = true,
            "cmd" | "command" | "super" | "logo" | "meta" => want_meta = true,
            "cmdorctrl" | "primary" => {
                if cfg!(target_os = "macos") {
                    want_meta = true;
                } else {
                    want_ctrl = true;
                }
            }
            _ => return None,
        }
    }
    Some((want_shift, want_ctrl, want_alt, want_meta, key_part))
}

/// Matches a keyboard chord against enabled non-separator menu shortcuts, returning the triggered item id.
pub fn match_menu_shortcut(menus: &[MenuSpec], key: &str, mods: KeyModifiers) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    for menu in menus {
        for item in &menu.items {
            if !item.enabled || item.separator || item.id.is_empty() || item.shortcut.is_empty() {
                continue;
            }
            let Some((want_shift, want_ctrl, want_alt, want_meta, key_part)) =
                parse_shortcut_combo(&item.shortcut)
            else {
                continue;
            };
            if mods.shift != want_shift
                || mods.ctrl != want_ctrl
                || mods.alt != want_alt
                || mods.meta != want_meta
            {
                continue;
            }
            let key_matches = key.eq_ignore_ascii_case(key_part)
                || (key_part.eq_ignore_ascii_case("Plus") && key == "+");
            if key_matches {
                return Some(item.id.clone());
            }
        }
    }
    None
}

impl fmt::Display for MouseButton {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Middle => "Middle",
            Self::Other => "Other",
        };
        f.write_str(name)
    }
}
