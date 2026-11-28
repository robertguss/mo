## Native 2D GUI rendering, windowing, events, text measurement, and clipboard for `Display`.
module Display
expose Color(..),
rgb,
rgba,
hex,
hex_rgba,
WindowSpec(..),
window_spec,
Modifiers(..),
no_modifiers,
MouseButton(..),
Cursor(..),
GradientStop(..),
DrawCmd(..),
MenuItem(..),
Menu(..),
menu_item,
menu_separator,
menu,
encode_menus,
Event(..),
DisplayError(..),
TextMetrics(..),
AppAction(..),
encode_draw_cmds,
encode_event,
encode_events,
decode_event,
open,
present,
poll_events,
set_cursor,
measure_text,
clipboard_get,
clipboard_set,
render_png,
open_file_dialog,
save_file_dialog,
open_folder_dialog,
set_menu,
load_font,
fake,
fake_with_dialogs,
run_app

## An RGBA color with 8-bit channels (`0..=255`).
struct Color
  r: Int
  g: Int
  b: Int
  a: Int
end

## Configuration passed to `Display.open` / `display.open`.
struct WindowSpec
  title: Text
  width: Int
  height: Int
  min_width: Int
  min_height: Int
  resizable?: Bool
end

## Active keyboard modifier flags for mouse, scroll, and key events.
struct Modifiers
  shift?: Bool
  ctrl?: Bool
  alt?: Bool
  meta?: Bool
end

## Pointer button reported on `MouseDown` and `MouseUp` events.
enum MouseButton
  MouseLeft
  MouseRight
  MouseMiddle
  MouseOther
end

## Standard desktop pointer cursor shape.
enum Cursor
  CursorDefault
  CursorPointer
  CursorText
  CursorWait
  CursorCrosshair
  CursorNotAllowed
  CursorGrab
  CursorGrabbing
  CursorEwResize
  CursorNsResize
end

## One stop along a `FillLinearGradient` (`pos` in `0.0..=1.0`).
struct GradientStop
  pos: Float
  color: Color
end

## Hardware-independent 2D retained-frame draw command encoded into the `MODR` v1 stream.
enum DrawCmd
  Clear(color: Color)
  FillRect(x: Float, y: Float, w: Float, h: Float, color: Color, radius: Float)
  StrokeRect(x: Float, y: Float, w: Float, h: Float, color: Color, line_width: Float, radius: Float)
  FillLinearGradient(
    x: Float,
    y: Float,
    w: Float,
    h: Float,
    radius: Float,
    angle_deg: Float,
    stops: List(GradientStop)
  )
  DrawText(
    x: Float,
    y: Float,
    text: Text,
    color: Color,
    font_size: Float,
    bold?: Bool,
    italic?: Bool,
    monospace?: Bool,
    underline?: Bool
  )
  DrawLine(x1: Float, y1: Float, x2: Float, y2: Float, color: Color, line_width: Float)
  PushClip(x: Float, y: Float, w: Float, h: Float, radius: Float)
  PopClip
  PushOpacity(alpha: Float)
  PopOpacity
  BoxShadow(
    x: Float,
    y: Float,
    w: Float,
    h: Float,
    radius: Float,
    dx: Float,
    dy: Float,
    blur: Float,
    color: Color
  )
  FillCircle(cx: Float, cy: Float, r: Float, color: Color)
  StrokeCircle(cx: Float, cy: Float, r: Float, color: Color, line_width: Float)
  DrawPolyline(
    points: List((Float, Float)),
    fill_color: Option(Color),
    stroke_color: Option(Color),
    line_width: Float,
    closed?: Bool
  )
  DrawImage(x: Float, y: Float, w: Float, h: Float, img_w: Int, img_h: Int, rgba: Bytes)
  DrawTextFont(
    x: Float,
    y: Float,
    text: Text,
    font_family: Text,
    color: Color,
    font_size: Float,
    bold?: Bool,
    italic?: Bool,
    monospace?: Bool,
    underline?: Bool
  )
end

## One item inside an application menu bar dropdown.
struct MenuItem
  id: Text
  label: Text
  shortcut: Text
  enabled?: Bool
  separator?: Bool
end

## One top-level menu in an application menu bar.
struct Menu
  label: Text
  items: List(MenuItem)
end

## Normalized input and window-lifecycle event returned by `poll_events`.
enum Event
  CloseRequested
  Resized(width: Int, height: Int, scale: Float)
  RedrawRequested
  FocusChanged(focused?: Bool)
  MouseMove(x: Float, y: Float, modifiers: Modifiers)
  MouseDown(x: Float, y: Float, button: MouseButton, modifiers: Modifiers)
  MouseUp(x: Float, y: Float, button: MouseButton, modifiers: Modifiers)
  Scroll(dx: Float, dy: Float, modifiers: Modifiers)
  KeyDown(key: Text, modifiers: Modifiers, repeat?: Bool)
  KeyUp(key: Text, modifiers: Modifiers)
  TextInput(text: Text)
  FileDropped(path: Text)
  MenuTriggered(id: Text)
end

## Typed error returned by windowing, rendering, and clipboard operations.
enum DisplayError
  DisplayClosed
  HeadlessBuild(reason: Text)
  WindowFailed(reason: Text)
  InvalidDrawStream(reason: Text)
  ClipboardFailed(reason: Text)
  RenderFailed(reason: Text)
end

## Logical pixel width and height measured by the host `cosmic-text` shaper.
struct TextMetrics
  width: Float
  height: Float
end

## Control action returned by `on_event` inside `Display.run_app`.
enum AppAction(S)
  Continue(state: S)
  Redraw(state: S)
  SetTitle(title: Text, state: S)
  SetCursor(cursor: Cursor, state: S)
  Quit(exit_code: Int, state: S)
end

fn clamp_channel(v: Int) : Int
  if v < 0: 0 else if v > 255: 255 else: v
end

## Constructs an opaque `Color` from red, green, and blue channels (`0..=255`).
fn rgb(r: Int, g: Int, b: Int) : Color
  Color(r: clamp_channel(r), g: clamp_channel(g), b: clamp_channel(b), a: 255)
end

## Constructs a `Color` from red, green, blue, and alpha channels (`0..=255`).
fn rgba(r: Int, g: Int, b: Int, a: Int) : Color
  Color(r: clamp_channel(r), g: clamp_channel(g), b: clamp_channel(b), a: clamp_channel(a))
end

## Constructs an opaque `Color` from a 24-bit `0xRRGGBB` integer.
fn hex(rgb_value: Int) : Color
  r = (rgb_value.floor_div(65536)).floor_mod(256)
  g = (rgb_value.floor_div(256)).floor_mod(256)
  b = rgb_value.floor_mod(256)
  Color(r: r, g: g, b: b, a: 255)
end

## Constructs a `Color` from a 32-bit `0xRRGGBBAA` integer.
fn hex_rgba(rgba_value: Int) : Color
  r = (rgba_value.floor_div(16777216)).floor_mod(256)
  g = (rgba_value.floor_div(65536)).floor_mod(256)
  b = (rgba_value.floor_div(256)).floor_mod(256)
  a = rgba_value.floor_mod(256)
  Color(r: r, g: g, b: b, a: a)
end

## Default resizable `WindowSpec` (`min_width = 160`, `min_height = 120`).
fn window_spec(title: Text, width: Int, height: Int) : WindowSpec
  WindowSpec(
    title: title,
    width: width,
    height: height,
    min_width: 160,
    min_height: 120,
    resizable?: true
  )
end

## Default `Modifiers` with no modifier keys held.
fn no_modifiers() : Modifiers
  Modifiers(shift?: false, ctrl?: false, alt?: false, meta?: false)
end

byte_0 = 0.to_byte or stop "Display byte_0"
byte_1 = 1.to_byte or stop "Display byte_1"

hex_bytes = (
  Bytes.from_hex(
    "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fafbfcfdfeff"
  ) or
    stop "Display hex_bytes"
)
  .to_list

fn byte_at(n: Int) : Byte
  hex_bytes.get(clamp_channel(n)) or byte_0
end

fn one_byte(n: Int) : Bytes
  Bytes.from_list([byte_at(n)])
end

fn bool_byte(flag?: Bool) : Bytes
  if flag?: Bytes.from_list([byte_1]) else: Bytes.from_list([byte_0])
end

fn fx_bytes(v: Float) : Bytes
  raw = if v.nan? or v.infinite?
    0
  else
    case (v * 65536.0).round.to_decimal
      Some(d): d.to_int or 0
      None: 0
    end
  end
  Bytes.from_i64_be(raw)
end

fn color_bytes(c: Color) : Bytes
  Bytes.from_list([byte_at(c.r), byte_at(c.g), byte_at(c.b), byte_at(c.a)])
end

fn opt_color_bytes(opt: Option(Color)) : Bytes
  case opt
    Some(c): Bytes.from_list([byte_1, byte_at(c.r), byte_at(c.g), byte_at(c.b), byte_at(c.a)])
    None: Bytes.from_list([byte_0, byte_0, byte_0, byte_0, byte_0])
  end
end

fn str_bytes(s: Text) : Bytes
  raw = s.bytes
  len = if raw.size > 4294967295: 4294967295 else: raw.size
  Bytes.join([Bytes.from_u32_be(len), raw.slice(0, len)])
end

fn modifiers_to_int(m: Modifiers) : Int
  (if m.shift?: 1 else: 0) + (if m.ctrl?: 2 else: 0) + (if m.alt?: 4 else: 0) + (
    if m.meta?: 8 else: 0
  )
end

fn int_to_modifiers(bits: Int) : Modifiers
  Modifiers(
    shift?: bits.floor_mod(2) == 1,
    ctrl?: (bits.floor_div(2)).floor_mod(2) == 1,
    alt?: (bits.floor_div(4)).floor_mod(2) == 1,
    meta?: (bits.floor_div(8)).floor_mod(2) == 1
  )
end

fn mouse_button_to_int(btn: MouseButton) : Int
  case btn
    MouseLeft: 0
    MouseRight: 1
    MouseMiddle: 2
    MouseOther: 3
  end
end

fn int_to_mouse_button(code: Int) : Option(MouseButton)
  case code
    0: Some(MouseLeft)
    1: Some(MouseRight)
    2: Some(MouseMiddle)
    3: Some(MouseOther)
    _: None
  end
end

fn cursor_to_int(c: Cursor) : Int
  case c
    CursorDefault: 0
    CursorPointer: 1
    CursorText: 2
    CursorWait: 3
    CursorCrosshair: 4
    CursorNotAllowed: 5
    CursorGrab: 6
    CursorGrabbing: 7
    CursorEwResize: 8
    CursorNsResize: 9
  end
end

fn parse_error(raw: Text) : DisplayError
  if raw == "closed: window has been closed" or raw.starts_with?("closed:")
    DisplayClosed
  else if raw.starts_with?("headless_build:")
    HeadlessBuild(reason: raw.drop_prefix("headless_build:") or raw)
  else if raw.starts_with?("window_failed:")
    WindowFailed(reason: raw.drop_prefix("window_failed:") or raw)
  else if raw.starts_with?("invalid_draw_stream:")
    InvalidDrawStream(reason: raw.drop_prefix("invalid_draw_stream:") or raw)
  else if raw.starts_with?("clipboard_failed:")
    ClipboardFailed(reason: raw.drop_prefix("clipboard_failed:") or raw)
  else if raw.starts_with?("render_failed:")
    RenderFailed(reason: raw.drop_prefix("render_failed:") or raw)
  else
    WindowFailed(reason: raw)
  end
end

## Encodes a list of `DrawCmd` values into a `MODR` v1 binary stream (`crates/mo-gui`).
fn encode_draw_cmds(cmds: List(DrawCmd)) : Bytes
  examples
    encode_draw_cmds([Clear(color: hex(0x000000))]).slice(0, 4) == "MODR".bytes
  end

  var chunks = ["MODR".bytes, Bytes.from_u16_be(1), Bytes.from_u32_be(cmds.size)]
  for cmd in cmds
    case cmd
      Clear(color: c): chunks = chunks.append(one_byte(1)).append(color_bytes(c))
      FillRect(x: x, y: y, w: w, h: h, color: c, radius: r): chunks = chunks.append(one_byte(2))
        .append(fx_bytes(x)).append(fx_bytes(y)).append(fx_bytes(w)).append(fx_bytes(h)).append(
          color_bytes(c)
        ).append(fx_bytes(r))
      StrokeRect(x: x, y: y, w: w, h: h, color: c, line_width: lw, radius: r): chunks = chunks
        .append(one_byte(3)).append(fx_bytes(x)).append(fx_bytes(y)).append(fx_bytes(w)).append(
          fx_bytes(h)
        ).append(color_bytes(c)).append(fx_bytes(lw)).append(fx_bytes(r))
      FillLinearGradient(x: x, y: y, w: w, h: h, radius: r, angle_deg: a, stops: stops):
        stop_cnt = if stops.size > 256: 256 else: stops.size
        chunks = chunks.append(one_byte(4)).append(fx_bytes(x)).append(fx_bytes(y)).append(
          fx_bytes(w)
        ).append(fx_bytes(h)).append(fx_bytes(r)).append(fx_bytes(a)).append(
          Bytes.from_u16_be(stop_cnt)
        )
        var i = 0
        for s in stops
          if i < stop_cnt
            chunks = chunks.append(fx_bytes(s.pos)).append(color_bytes(s.color))
            i += 1
          end
        end
      DrawText(
        x: x,
        y: y,
        text: txt,
        color: c,
        font_size: fs,
        bold?: b,
        italic?: it,
        monospace?: mo,
        underline?: ul
      ): chunks = chunks.append(one_byte(5)).append(fx_bytes(x)).append(fx_bytes(y)).append(
        str_bytes(txt)
      ).append(color_bytes(c)).append(fx_bytes(fs)).append(bool_byte(b)).append(bool_byte(it))
        .append(bool_byte(mo)).append(bool_byte(ul))
      DrawLine(x1: x1, y1: y1, x2: x2, y2: y2, color: c, line_width: lw): chunks = chunks.append(
        one_byte(6)
      ).append(fx_bytes(x1)).append(fx_bytes(y1)).append(fx_bytes(x2)).append(fx_bytes(y2)).append(
        color_bytes(c)
      ).append(fx_bytes(lw))
      PushClip(x: x, y: y, w: w, h: h, radius: r): chunks = chunks.append(one_byte(7)).append(
        fx_bytes(x)
      ).append(fx_bytes(y)).append(fx_bytes(w)).append(fx_bytes(h)).append(fx_bytes(r))
      PopClip: chunks = chunks.append(one_byte(8))
      PushOpacity(alpha: a): chunks = chunks.append(one_byte(9)).append(fx_bytes(a))
      PopOpacity: chunks = chunks.append(one_byte(10))
      BoxShadow(x: x, y: y, w: w, h: h, radius: r, dx: dx, dy: dy, blur: bl, color: c): chunks = chunks
        .append(one_byte(11)).append(fx_bytes(x)).append(fx_bytes(y)).append(fx_bytes(w)).append(
          fx_bytes(h)
        ).append(fx_bytes(r)).append(fx_bytes(dx)).append(fx_bytes(dy)).append(fx_bytes(bl)).append(
          color_bytes(c)
        )
      FillCircle(cx: cx, cy: cy, r: r, color: c): chunks = chunks.append(one_byte(12)).append(
        fx_bytes(cx)
      ).append(fx_bytes(cy)).append(fx_bytes(r)).append(color_bytes(c))
      StrokeCircle(cx: cx, cy: cy, r: r, color: c, line_width: lw): chunks = chunks.append(
        one_byte(13)
      ).append(fx_bytes(cx)).append(fx_bytes(cy)).append(fx_bytes(r)).append(color_bytes(c)).append(
        fx_bytes(lw)
      )
      DrawPolyline(points: pts, fill_color: fc, stroke_color: sc, line_width: lw, closed?: cl):
        chunks = chunks.append(one_byte(14)).append(Bytes.from_u32_be(pts.size))
        for p in pts
          chunks = chunks.append(fx_bytes(p.0)).append(fx_bytes(p.1))
        end
        chunks = chunks.append(opt_color_bytes(fc)).append(opt_color_bytes(sc)).append(fx_bytes(lw))
          .append(bool_byte(cl))
      DrawImage(x: x, y: y, w: w, h: h, img_w: iw, img_h: ih, rgba: pixels):
        safe_iw = if iw < 0: 0 else: iw
        safe_ih = if ih < 0: 0 else: ih
        safe_len = if pixels.size > 4294967295: 4294967295 else: pixels.size
        chunks = chunks.append(one_byte(15)).append(fx_bytes(x)).append(fx_bytes(y)).append(
          fx_bytes(w)
        ).append(fx_bytes(h)).append(Bytes.from_u32_be(safe_iw)).append(Bytes.from_u32_be(safe_ih))
          .append(Bytes.from_u32_be(safe_len)).append(pixels.slice(0, safe_len))
      DrawTextFont(
        x: x,
        y: y,
        text: txt,
        font_family: fam,
        color: c,
        font_size: fs,
        bold?: b,
        italic?: it,
        monospace?: mo,
        underline?: ul
      ): chunks = chunks.append(one_byte(16)).append(fx_bytes(x)).append(fx_bytes(y)).append(
        str_bytes(txt)
      ).append(str_bytes(fam)).append(color_bytes(c)).append(fx_bytes(fs)).append(bool_byte(b))
        .append(bool_byte(it)).append(bool_byte(mo)).append(bool_byte(ul))
    end
  end
  Bytes.join(chunks)
end

## Creates an enabled, non-separator `MenuItem`.
fn menu_item(id: Text, label: Text, shortcut: Text) : MenuItem
  MenuItem(id: id, label: label, shortcut: shortcut, enabled?: true, separator?: false)
end

## Creates a horizontal separator `MenuItem`.
fn menu_separator() : MenuItem
  MenuItem(id: "", label: "", shortcut: "", enabled?: true, separator?: true)
end

## Creates a top-level `Menu`.
fn menu(label: Text, items: List(MenuItem)) : Menu
  Menu(label: label, items: items)
end

## Encodes `menus` into a `MOMN` v1 binary menu bar stream.
fn encode_menus(menus: List(Menu)) : Bytes
  var chunks = ["MOMN".bytes, Bytes.from_u32_be(menus.size)]
  for m in menus
    chunks = chunks.append(str_bytes(m.label)).append(Bytes.from_u32_be(m.items.size))
    for item in m.items
      flags = (if item.enabled?: 1 else: 0) + (if item.separator?: 2 else: 0)
      chunks = chunks.append(str_bytes(item.id)).append(str_bytes(item.label)).append(
        str_bytes(item.shortcut)
      ).append(one_byte(flags))
    end
  end
  Bytes.join(chunks)
end

## Encodes a single `Event` into the wire byte record used by `Display.fake` and host polling.
fn encode_event(ev: Event) : Bytes
  case ev
    CloseRequested: one_byte(1)
    Resized(width: w, height: h, scale: s): Bytes.join([
      one_byte(2),
      Bytes.from_i64_be(w),
      Bytes.from_i64_be(h),
      fx_bytes(s)
    ])
    RedrawRequested: one_byte(3)
    FocusChanged(focused?: f): Bytes.join([one_byte(4), bool_byte(f)])
    MouseMove(x: x, y: y, modifiers: m): Bytes.join([
      one_byte(5),
      fx_bytes(x),
      fx_bytes(y),
      one_byte(modifiers_to_int(m))
    ])
    MouseDown(x: x, y: y, button: b, modifiers: m): Bytes.join([
      one_byte(6),
      fx_bytes(x),
      fx_bytes(y),
      one_byte(mouse_button_to_int(b)),
      one_byte(modifiers_to_int(m))
    ])
    MouseUp(x: x, y: y, button: b, modifiers: m): Bytes.join([
      one_byte(7),
      fx_bytes(x),
      fx_bytes(y),
      one_byte(mouse_button_to_int(b)),
      one_byte(modifiers_to_int(m))
    ])
    Scroll(dx: dx, dy: dy, modifiers: m): Bytes.join([
      one_byte(8),
      fx_bytes(dx),
      fx_bytes(dy),
      one_byte(modifiers_to_int(m))
    ])
    KeyDown(key: k, modifiers: m, repeat?: r): Bytes.join([
      one_byte(9),
      str_bytes(k),
      one_byte(modifiers_to_int(m)),
      bool_byte(r)
    ])
    KeyUp(key: k, modifiers: m): Bytes.join([
      one_byte(10),
      str_bytes(k),
      one_byte(modifiers_to_int(m))
    ])
    TextInput(text: t): Bytes.join([one_byte(11), str_bytes(t)])
    FileDropped(path: p): Bytes.join([one_byte(12), str_bytes(p)])
    MenuTriggered(id: id): Bytes.join([one_byte(13), str_bytes(id)])
  end
end

## Encodes a list of `Event` values for `Display.fake`.
fn encode_events(events: List(Event)) : List(Bytes)
  events.map(encode_event)
end

fn read_u8(bs: Bytes, pos: Int) : Option(Int)
  case bs.get(pos)
    Some(b): Some(b.to_int)
    None: None
  end
end

fn read_bool(bs: Bytes, pos: Int) : Option(Bool)
  case read_u8(bs, pos)
    Some(0): Some(false)
    Some(1): Some(true)
    Some(_) | None: None
  end
end

fn read_fx(bs: Bytes, pos: Int) : Option(Float)
  case bs.i64_be_at(pos)
    Some(raw): Some(raw.to_float / 65536.0)
    None: None
  end
end

fn read_text(bs: Bytes, pos: Int) : Option((Text, Int))
  len = try bs.u32_be_at(pos)
  end_pos = pos + 4 + len
  return None if end_pos > bs.size
  txt = try bs.slice(pos + 4, end_pos).decode_utf8
  Some((txt, end_pos))
end

## Decodes a single wire byte record into an `Event`, returning `None` if malformed.
fn decode_event(raw: Bytes) : Option(Event)
  examples
    decode_event(encode_event(CloseRequested)) == Some(CloseRequested)
    decode_event(encode_event(TextInput(text: "hi"))) == Some(TextInput(text: "hi"))
  end

  tag = try read_u8(raw, 0)
  case tag
    1:
      return None if raw.size != 1
      Some(CloseRequested)
    2:
      return None if raw.size != 25
      w = try raw.i64_be_at(1)
      h = try raw.i64_be_at(9)
      sc = try read_fx(raw, 17)
      Some(Resized(width: w, height: h, scale: sc))
    3:
      return None if raw.size != 1
      Some(RedrawRequested)
    4:
      return None if raw.size != 2
      f = try read_bool(raw, 1)
      Some(FocusChanged(focused?: f))
    5:
      return None if raw.size != 18
      x = try read_fx(raw, 1)
      y = try read_fx(raw, 9)
      m = try read_u8(raw, 17)
      Some(MouseMove(x: x, y: y, modifiers: int_to_modifiers(m)))
    6:
      return None if raw.size != 19
      x = try read_fx(raw, 1)
      y = try read_fx(raw, 9)
      b_raw = try read_u8(raw, 17)
      b = try int_to_mouse_button(b_raw)
      m = try read_u8(raw, 18)
      Some(MouseDown(x: x, y: y, button: b, modifiers: int_to_modifiers(m)))
    7:
      return None if raw.size != 19
      x = try read_fx(raw, 1)
      y = try read_fx(raw, 9)
      b_raw = try read_u8(raw, 17)
      b = try int_to_mouse_button(b_raw)
      m = try read_u8(raw, 18)
      Some(MouseUp(x: x, y: y, button: b, modifiers: int_to_modifiers(m)))
    8:
      return None if raw.size != 18
      dx = try read_fx(raw, 1)
      dy = try read_fx(raw, 9)
      m = try read_u8(raw, 17)
      Some(Scroll(dx: dx, dy: dy, modifiers: int_to_modifiers(m)))
    9:
      (k, next_pos) = try read_text(raw, 1)
      return None if raw.size != next_pos + 2
      m = try read_u8(raw, next_pos)
      r = try read_bool(raw, next_pos + 1)
      Some(KeyDown(key: k, modifiers: int_to_modifiers(m), repeat?: r))
    10:
      (k, next_pos) = try read_text(raw, 1)
      return None if raw.size != next_pos + 1
      m = try read_u8(raw, next_pos)
      Some(KeyUp(key: k, modifiers: int_to_modifiers(m)))
    11:
      (t, next_pos) = try read_text(raw, 1)
      return None if raw.size != next_pos
      Some(TextInput(text: t))
    12:
      (p, next_pos) = try read_text(raw, 1)
      return None if raw.size != next_pos
      Some(FileDropped(path: p))
    13:
      (id, next_pos) = try read_text(raw, 1)
      return None if raw.size != next_pos
      Some(MenuTriggered(id: id))
    _: None
  end
end

## Opens a window using `spec` and maps raw host errors into `DisplayError`.
fn open(display: Display, spec: WindowSpec) : Result(Display.Window, DisplayError)
  case display.open_raw(
    spec.title,
    spec.width,
    spec.height,
    spec.min_width,
    spec.min_height,
    spec.resizable?
  )
    Ok(win): Ok(win)
    Error(raw): Error(parse_error(raw))
  end
end

## Encodes `cmds` into `MODR` v1 bytes and presents the frame to `window`.
fn present(window: Display.Window, cmds: List(DrawCmd)) : Result(Unit, DisplayError)
  stream = encode_draw_cmds(cmds)
  case window.present_raw(stream)
    Ok(_): Ok(Unit)
    Error(raw): Error(parse_error(raw))
  end
end

## Polls window events up to `timeout` and decodes valid `Event` records.
fn poll_events(window: Display.Window, timeout: Duration) : Result(List(Event), DisplayError)
  case window.poll_events_raw(timeout)
    Ok(raw_list):
      var decoded = []
      for raw in raw_list
        if decode_event(raw) is Some(ev)
          decoded = decoded.append(ev)
        end
      end
      Ok(decoded)
    Error(raw): Error(parse_error(raw))
  end
end

## Updates the window's pointer cursor shape.
fn set_cursor(window: Display.Window, cursor: Cursor) : Result(Unit, DisplayError)
  case window.set_cursor_raw(cursor_to_int(cursor))
    Ok(_): Ok(Unit)
    Error(raw): Error(parse_error(raw))
  end
end

## Measures `text` with the window's `cosmic-text` shaper and returns `TextMetrics`.
fn measure_text(
  window: Display.Window,
  text: Text,
  font_size: Float,
  bold: Bool,
  italic: Bool,
  monospace: Bool
) : TextMetrics
  (w, h) = window.measure_text_raw(text, font_size, bold, italic, monospace)
  TextMetrics(width: w, height: h)
end

## Reads UTF-8 text from the clipboard (OS clipboard on real windows, in-memory on `Display.fake`).
fn clipboard_get(window: Display.Window) : Result(Text, DisplayError)
  case window.clipboard_get_raw
    Ok(t): Ok(t)
    Error(raw): Error(parse_error(raw))
  end
end

## Writes UTF-8 text to the clipboard (OS clipboard on real windows, in-memory on `Display.fake`).
fn clipboard_set(window: Display.Window, text: Text) : Result(Unit, DisplayError)
  case window.clipboard_set_raw(text)
    Ok(_): Ok(Unit)
    Error(raw): Error(parse_error(raw))
  end
end

## Encodes the window's most recently presented framebuffer as PNG bytes.
fn render_png(window: Display.Window) : Result(Bytes, DisplayError)
  case window.render_png_raw
    Ok(png): Ok(png)
    Error(raw): Error(parse_error(raw))
  end
end

## Opens a native file-selection dialog and returns `Some(path)` or `None` if cancelled.
fn open_file_dialog(window: Display.Window, title: Text, filter_ext: Text) : Result(
  Option(Text),
  DisplayError
)
  case window.file_dialog_raw(0, title, "", filter_ext)
    Ok(p): Ok(p)
    Error(raw): Error(parse_error(raw))
  end
end

## Opens a native save-file dialog pre-filled with `default_name`.
fn save_file_dialog(window: Display.Window, title: Text, default_name: Text, filter_ext: Text) : Result(
  Option(Text),
  DisplayError
)
  case window.file_dialog_raw(1, title, default_name, filter_ext)
    Ok(p): Ok(p)
    Error(raw): Error(parse_error(raw))
  end
end

## Opens a native folder-selection dialog and returns `Some(path)` or `None` if cancelled.
fn open_folder_dialog(window: Display.Window, title: Text) : Result(Option(Text), DisplayError)
  case window.file_dialog_raw(2, title, "", "")
    Ok(p): Ok(p)
    Error(raw): Error(parse_error(raw))
  end
end

## Registers top-level application menus and keyboard shortcuts on `window`.
fn set_menu(window: Display.Window, menus: List(Menu)) : Result(Unit, DisplayError)
  case window.set_menu_raw(encode_menus(menus))
    Ok(_): Ok(Unit)
    Error(raw): Error(parse_error(raw))
  end
end

## Validates and loads custom TTF/OTF/TTC font bytes into `window`'s renderer.
fn load_font(window: Display.Window, font_bytes: Bytes) : Result(Int, DisplayError)
  case window.load_font_raw(font_bytes)
    Ok(n): Ok(n)
    Error(raw): Error(parse_error(raw))
  end
end

## Compiler-lowered scripted fake display for spec blocks and `mo test` (reference 12.4).
fn fake(events: List(Event)) : Display
  if events.empty?
    stop "compiler-lowered Display.fake"
  else
    stop "compiler-lowered Display.fake"
  end
end

## Compiler-lowered scripted fake display with pre-queued file dialog results (reference 12.4).
fn fake_with_dialogs(events: List(Event), dialogs: List(Option(Text))) : Display
  if events.empty? and dialogs.empty?
    stop "compiler-lowered Display.fake_with_dialogs"
  else
    stop "compiler-lowered Display.fake_with_dialogs"
  end
end

## Opens `spec`, renders `initial`, and runs the event-render loop until `CloseRequested` or `Quit`.
fn run_app(
  display: Display,
  spec: WindowSpec,
  initial: S,
  on_event: fn(Display.Window, S, Event) : AppAction(S),
  render: fn(Display.Window, S) : List(DrawCmd)
) : Result((Int, S), DisplayError)
  win = try open(display, spec)
  var state = initial
  var dirty? = true
  var running? = true
  var exit_code = 0

  while running?
    if dirty?
      cmds = render(win, state)
      case present(win, cmds)
        Ok(_): Unit
        Error(err):
          win.close
          return Error(err)
      end
      dirty? = false
    end

    case poll_events(win, 16.milliseconds)
      Error(DisplayClosed): running? = false
      Error(err):
        win.close
        return Error(err)
      Ok(events):
        for ev in events
          if running?
            is_close? = ev is CloseRequested
            is_resize_or_redraw? = ev is Resized(width: _, height: _, scale: _) or
              ev is RedrawRequested
            case on_event(win, state, ev)
              Continue(state: next):
                state = next
                if is_resize_or_redraw?
                  dirty? = true
                end
              Redraw(state: next):
                state = next
                dirty? = true
              SetTitle(title: title, state: next):
                state = next
                _t = win.set_title(title)
              SetCursor(cursor: cursor, state: next):
                state = next
                _c = set_cursor(win, cursor)
              Quit(exit_code: code, state: next):
                state = next
                exit_code = code
                running? = false
            end
            if is_close? and running?
              running? = false
            end
          end
        end
    end
  end

  win.close
  Ok((exit_code, state))
end

test "event binary round-trip covers all variants"
  m = Modifiers(shift?: true, ctrl?: false, alt?: true, meta?: true)
  evs = [
    CloseRequested,
    Resized(width: 1024, height: 768, scale: 2.0),
    RedrawRequested,
    FocusChanged(focused?: true),
    MouseMove(x: 12.5, y: 34.25, modifiers: m),
    MouseDown(x: 10.0, y: 20.0, button: MouseLeft, modifiers: m),
    MouseUp(x: 15.0, y: 25.0, button: MouseRight, modifiers: no_modifiers()),
    Scroll(dx: -1.5, dy: 42.0, modifiers: m),
    KeyDown(key: "Enter", modifiers: m, repeat?: true),
    KeyUp(key: "Escape", modifiers: no_modifiers()),
    TextInput(text: "hello €"),
    FileDropped(path: "/tmp/note.html"),
    MenuTriggered(id: "file.save")
  ]
  for ev in evs
    assert decode_event(encode_event(ev)) == Some(ev)
  end
  assert decode_event(Bytes.empty) == None
end

test "fake display presents all draw commands, updates size/clipboard, and renders PNG"
  disp = Display.fake([Resized(width: 400, height: 300, scale: 1.5), TextInput(text: "ok")])
  win = case open(disp, window_spec("Mo Test", 200, 120))
    Ok(w): w
    Error(_): stop "open failed"
  end
  assert win.size == (200, 120)
  assert win.scale_factor == 1.0

  evs1 = case poll_events(win, 0.milliseconds)
    Ok(l): l
    Error(_): []
  end
  assert evs1 == [Resized(width: 400, height: 300, scale: 1.5)]
  assert win.size == (400, 300)
  assert win.scale_factor == 1.5

  tm = measure_text(win, "Hello Mo", 16.0, false, false, false)
  assert tm.width > 5.0
  assert tm.height >= 16.0

  assert clipboard_set(win, "mo-clip") == Ok(Unit)
  assert clipboard_get(win) == Ok("mo-clip")

  px = Bytes.from_list([byte_at(255), byte_at(0), byte_at(0), byte_at(255)])
  cmds = [
    Clear(color: hex(0x0F172A)),
    FillLinearGradient(
      x: 10.0,
      y: 10.0,
      w: 180.0,
      h: 40.0,
      radius: 8.0,
      angle_deg: 90.0,
      stops: [
        GradientStop(pos: 0.0, color: hex(0x1E293B)),
        GradientStop(pos: 1.0, color: hex(0x0284C7))
      ]
    ),
    BoxShadow(
      x: 20.0,
      y: 60.0,
      w: 120.0,
      h: 60.0,
      radius: 8.0,
      dx: 0.0,
      dy: 3.0,
      blur: 6.0,
      color: rgba(0, 0, 0, 100)
    ),
    FillRect(x: 20.0, y: 60.0, w: 120.0, h: 60.0, color: hex(0xFFFFFF), radius: 8.0),
    StrokeRect(
      x: 20.0,
      y: 60.0,
      w: 120.0,
      h: 60.0,
      color: hex(0x38BDF8),
      line_width: 2.0,
      radius: 8.0
    ),
    PushClip(x: 20.0, y: 60.0, w: 120.0, h: 60.0, radius: 4.0),
    DrawText(
      x: 30.0,
      y: 78.0,
      text: "Display",
      color: hex(0x0F172A),
      font_size: 16.0,
      bold?: true,
      italic?: false,
      monospace?: false,
      underline?: true
    ),
    PopClip,
    PushOpacity(alpha: 0.7),
    FillCircle(cx: 220.0, cy: 90.0, r: 16.0, color: hex(0x22C55E)),
    StrokeCircle(cx: 220.0, cy: 90.0, r: 20.0, color: hex(0xF8FAFC), line_width: 2.0),
    DrawLine(x1: 20.0, y1: 140.0, x2: 200.0, y2: 140.0, color: hex(0x94A3B8), line_width: 1.5),
    DrawPolyline(
      points: [(260.0, 60.0), (290.0, 60.0), (275.0, 95.0)],
      fill_color: Some(hex(0xF59E0B)),
      stroke_color: Some(hex(0xFFFFFF)),
      line_width: 1.5,
      closed?: true
    ),
    DrawImage(x: 310.0, y: 60.0, w: 24.0, h: 24.0, img_w: 1, img_h: 1, rgba: px),
    PopOpacity
  ]
  assert present(win, cmds) == Ok(Unit)
  png = case render_png(win)
    Ok(b): b
    Error(_): Bytes.empty
  end
  png_sig = Bytes.from_hex("89504e470d0a1a0a") or stop "png sig"
  assert png.slice(0, 8) == png_sig
  assert png.size > 100
  win.close
  assert win.size == (0, 0)
  assert render_png(win) == Error(DisplayClosed)
end

test "run_app dispatches events and exits on CloseRequested"
  disp = Display.fake([
    MouseDown(x: 10.0, y: 10.0, button: MouseLeft, modifiers: no_modifiers()),
    KeyDown(key: "+", modifiers: no_modifiers(), repeat?: false),
    CloseRequested
  ])
  res = run_app(
    disp,
    window_spec("Counter App", 320, 200),
    0,
    fn(_win, count, ev)
      case ev
        MouseDown(x: _, y: _, button: _, modifiers: _): Redraw(state: count + 1)
        KeyDown(key: k, modifiers: _, repeat?: _): if k == "+": Redraw(state: count + 10) else: Continue(
          state: count
        )
        CloseRequested: Quit(exit_code: 0, state: count)
        Resized(width: _, height: _, scale: _) | RedrawRequested | FocusChanged(focused?: _) | MouseMove(
          x: _,
          y: _,
          modifiers: _
        ) | MouseUp(x: _, y: _, button: _, modifiers: _) | Scroll(dx: _, dy: _, modifiers: _) | KeyUp(
          key: _,
          modifiers: _
        ) | TextInput(text: _) | FileDropped(path: _) | MenuTriggered(id: _): Continue(state: count)
      end
    end,
    fn(_win, _count) [Clear(color: hex(0x1E293B))] end
  )
  assert res == Ok((0, 11))
end

test "fake_with_dialogs, menus, DrawTextFont, and load_font"
  disp = Display.fake_with_dialogs(
    [MenuTriggered(id: "file.open"), CloseRequested],
    [Some("/tmp/picked.html"), None, Some("/tmp/saved.html")]
  )
  win = case open(disp, window_spec("Dialogs", 320, 200))
    Ok(w): w
    Error(_): stop "open failed"
  end
  menus = [
    menu(
      "File",
      [
        menu_item("file.open", "Open...", "CmdOrCtrl+O"),
        menu_separator(),
        menu_item("file.save", "Save...", "CmdOrCtrl+S")
      ]
    )
  ]
  menu_bytes = encode_menus(menus)
  assert menu_bytes.slice(0, 4) == "MOMN".bytes
  assert set_menu(win, menus) == Ok(Unit)
  assert open_file_dialog(win, "Open HTML", "html") == Ok(Some("/tmp/picked.html"))
  assert open_folder_dialog(win, "Choose Folder") == Ok(None)
  assert save_file_dialog(win, "Save HTML", "page.html", "html") == Ok(Some("/tmp/saved.html"))
  assert open_file_dialog(win, "After Queue", "") == Ok(None)

  bad_font = load_font(win, "corrupt font bytes".bytes)
  case bad_font
    Ok(_): stop "expected font error"
    Error(_): assert true
  end

  font_cmds = [
    Clear(color: hex(0xFFFFFF)),
    DrawTextFont(
      x: 16.0,
      y: 24.0,
      text: "Styled Custom Font",
      font_family: "Sans",
      color: hex(0x0F172A),
      font_size: 16.0,
      bold?: false,
      italic?: false,
      monospace?: false,
      underline?: true
    )
  ]
  assert present(win, font_cmds) == Ok(Unit)
  png = case render_png(win)
    Ok(b): b
    Error(_): stop "render_png failed"
  end
  png_sig = Bytes.from_hex("89504e470d0a1a0a") or stop "sig"
  assert png.slice(0, 8) == png_sig
  case poll_events(win, 0.milliseconds)
    Ok(evs1): assert evs1 == [MenuTriggered(id: "file.open")]
    Error(_): stop "poll failed"
  end
  case poll_events(win, 0.milliseconds)
    Ok(evs2): assert evs2 == [CloseRequested]
    Error(_): stop "poll 2 failed"
  end
  win.close
end
