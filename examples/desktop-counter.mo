## Interactive native GUI counter example built with pure-Mo `Display`.
module DesktopCounter
use Display

struct CounterState
  count: Int
  hovered: Text
  width: Int
  height: Int
end

fn point_in_rect?(px: Float, py: Float, x: Float, y: Float, w: Float, h: Float) : Bool
  px >= x and px <= x + w and py >= y and py <= y + h
end

fn hit_button(st: CounterState, x: Float, y: Float) : Text
  w = st.width.to_float
  cy = (st.height.to_float) / 2.0 + 36.0
  btn_w = 88.0
  btn_h = 44.0
  gap = 16.0
  total_w = btn_w * 3.0 + gap * 2.0
  start_x = (w - total_w) / 2.0

  if point_in_rect?(x, y, start_x, cy, btn_w, btn_h)
    "dec"
  else if point_in_rect?(x, y, start_x + btn_w + gap, cy, btn_w, btn_h)
    "reset"
  else if point_in_rect?(x, y, start_x + (btn_w + gap) * 2.0, cy, btn_w, btn_h)
    "inc"
  else
    ""
  end
end

fn render_counter(win: Display.Window, st: CounterState) : List(Display.DrawCmd)
  w = st.width.to_float
  h = st.height.to_float
  cy = h / 2.0 + 36.0
  btn_w = 88.0
  btn_h = 44.0
  gap = 16.0
  total_w = btn_w * 3.0 + gap * 2.0
  start_x = (w - total_w) / 2.0

  card_w = 340.0
  card_h = 220.0
  card_x = (w - card_w) / 2.0
  card_y = (h - card_h) / 2.0

  title_txt = "Mo Desktop Counter"
  title_m = win.measure_text(title_txt, 16.0, true, false, false)
  count_txt = "#{st.count}"
  count_m = win.measure_text(count_txt, 48.0, true, false, true)

  dec_bg = if st.hovered == "dec": Display.hex(0x334155) else: Display.hex(0x1E293B)
  rst_bg = if st.hovered == "reset": Display.hex(0x475569) else: Display.hex(0x334155)
  inc_bg = if st.hovered == "inc": Display.hex(0x0EA5E9) else: Display.hex(0x0284C7)

  [
    Display.Clear(color: Display.hex(0x0F172A)),
    Display.BoxShadow(
      x: card_x,
      y: card_y,
      w: card_w,
      h: card_h,
      radius: 14.0,
      dx: 0.0,
      dy: 8.0,
      blur: 18.0,
      color: Display.rgba(0, 0, 0, 120)
    ),
    Display.FillLinearGradient(
      x: card_x,
      y: card_y,
      w: card_w,
      h: card_h,
      radius: 14.0,
      angle_deg: 180.0,
      stops: [
        Display.GradientStop(pos: 0.0, color: Display.hex(0x1E293B)),
        Display.GradientStop(pos: 1.0, color: Display.hex(0x111827))
      ]
    ),
    Display.StrokeRect(
      x: card_x,
      y: card_y,
      w: card_w,
      h: card_h,
      color: Display.hex(0x334155),
      line_width: 1.5,
      radius: 14.0
    ),
    Display.DrawText(
      x: (w - title_m.width) / 2.0,
      y: card_y + 24.0,
      text: title_txt,
      color: Display.hex(0x94A3B8),
      font_size: 16.0,
      bold?: true,
      italic?: false,
      monospace?: false,
      underline?: false
    ),
    Display.DrawText(
      x: (w - count_m.width) / 2.0,
      y: card_y + 62.0,
      text: count_txt,
      color: Display.hex(0xF8FAFC),
      font_size: 48.0,
      bold?: true,
      italic?: false,
      monospace?: true,
      underline?: false
    ),
    Display.FillRect(x: start_x, y: cy, w: btn_w, h: btn_h, color: dec_bg, radius: 8.0),
    Display.StrokeRect(
      x: start_x,
      y: cy,
      w: btn_w,
      h: btn_h,
      color: Display.hex(0x475569),
      line_width: 1.0,
      radius: 8.0
    ),
    Display.DrawText(
      x: start_x + 38.0,
      y: cy + 12.0,
      text: "-",
      color: Display.hex(0xF8FAFC),
      font_size: 20.0,
      bold?: true,
      italic?: false,
      monospace?: false,
      underline?: false
    ),
    Display.FillRect(
      x: start_x + btn_w + gap,
      y: cy,
      w: btn_w,
      h: btn_h,
      color: rst_bg,
      radius: 8.0
    ),
    Display.DrawText(
      x: start_x + btn_w + gap + 21.0,
      y: cy + 14.0,
      text: "Reset",
      color: Display.hex(0xE2E8F0),
      font_size: 15.0,
      bold?: true,
      italic?: false,
      monospace?: false,
      underline?: false
    ),
    Display.FillRect(
      x: start_x + (btn_w + gap) * 2.0,
      y: cy,
      w: btn_w,
      h: btn_h,
      color: inc_bg,
      radius: 8.0
    ),
    Display.DrawText(
      x: start_x + (btn_w + gap) * 2.0 + 36.0,
      y: cy + 12.0,
      text: "+",
      color: Display.hex(0xFFFFFF),
      font_size: 20.0,
      bold?: true,
      italic?: false,
      monospace?: false,
      underline?: false
    )
  ]
end

fn handle_event(win: Display.Window, st: CounterState, ev: Display.Event) : Display.AppAction(
  CounterState
)
  case ev
    Display.CloseRequested: Display.Quit(exit_code: 0, state: st)
    Display.Resized(width: w, height: h, scale: _):
      var next = st
      next.width = w
      next.height = h
      Display.Redraw(state: next)
    Display.MouseMove(x: x, y: y, modifiers: _):
      h = hit_button(st, x, y)
      cursor = if h.empty?: Display.CursorDefault else: Display.CursorPointer
      _c = win.set_cursor(cursor)
      if h != st.hovered
        var next = st
        next.hovered = h
        Display.Redraw(state: next)
      else
        Display.Continue(state: st)
      end
    Display.MouseDown(x: x, y: y, button: btn_kind, modifiers: _):
      return Display.Continue(state: st) if btn_kind != Display.MouseLeft
      var next = st
      btn = hit_button(st, x, y)
      if btn == "inc"
        next.count = st.count + 1
      else if btn == "dec"
        next.count = st.count - 1
      else if btn == "reset"
        next.count = 0
      else
        return Display.Continue(state: st)
      end
      _t = win.set_title("Mo Counter (#{next.count})")
      Display.Redraw(state: next)
    Display.KeyDown(key: k, modifiers: _, repeat?: _):
      var next = st
      if k == "+" or k == "=" or k == "ArrowUp" or k == "ArrowRight"
        next.count = st.count + 1
        _t = win.set_title("Mo Counter (#{next.count})")
        Display.Redraw(state: next)
      else if k == "-" or k == "_" or k == "ArrowDown" or k == "ArrowLeft"
        next.count = st.count - 1
        _t = win.set_title("Mo Counter (#{next.count})")
        Display.Redraw(state: next)
      else if k == "r" or k == "R" or k == "0"
        next.count = 0
        _t = win.set_title("Mo Counter (0)")
        Display.Redraw(state: next)
      else if k == "Escape"
        Display.Quit(exit_code: 0, state: st)
      else
        Display.Continue(state: st)
      end
    Display.RedrawRequested | Display.FocusChanged(focused?: _) | Display.MouseUp(
      x: _,
      y: _,
      button: _,
      modifiers: _
    ) | Display.Scroll(dx: _, dy: _, modifiers: _) | Display.KeyUp(key: _, modifiers: _) | Display
      .TextInput(text: _) | Display.FileDropped(path: _) | Display.MenuTriggered(id: _): Display
      .Continue(state: st)
  end
end

fn main(display: Display) : Int
  initial = CounterState(count: 0, hovered: "", width: 460, height: 320)
  case Display.run_app(
    display,
    Display.window_spec("Mo Counter", 460, 320),
    initial,
    handle_event,
    render_counter
  )
    Ok((code, _)): code
    Error(_): 1
  end
end

test "counter handles button clicks, keyboard shortcuts, and renders PNG frame"
  # At 460x320: total_w=296, start_x=82, cy=196.
  # Button centers: dec=(126, 218), reset=(230, 218), inc=(334, 218).
  disp = Display.fake([
    Display.MouseMove(x: 334.0, y: 218.0, modifiers: Display.no_modifiers()),
    Display.MouseDown(
      x: 334.0,
      y: 218.0,
      button: Display.MouseLeft,
      modifiers: Display.no_modifiers()
    ),
    Display.MouseDown(
      x: 334.0,
      y: 218.0,
      button: Display.MouseLeft,
      modifiers: Display.no_modifiers()
    ),
    Display.KeyDown(key: "ArrowUp", modifiers: Display.no_modifiers(), repeat?: false),
    Display.MouseDown(
      x: 126.0,
      y: 218.0,
      button: Display.MouseLeft,
      modifiers: Display.no_modifiers()
    ),
    Display.MouseDown(
      x: 230.0,
      y: 218.0,
      button: Display.MouseLeft,
      modifiers: Display.no_modifiers()
    ),
    Display.KeyDown(key: "+", modifiers: Display.no_modifiers(), repeat?: false),
    Display.CloseRequested
  ])
  initial = CounterState(count: 0, hovered: "", width: 460, height: 320)
  res = Display.run_app(
    disp,
    Display.window_spec("Mo Counter", 460, 320),
    initial,
    handle_event,
    render_counter
  )
  ok? = case res
    Ok((code, final)): code == 0 and final.count == 1 and final.hovered == "inc"
    Error(_): false
  end
  assert ok?

  # Also render the frame directly and check non-trivial PNG output.
  win = case Display.fake([]).open(Display.window_spec("Snapshot", 460, 320))
    Ok(w): w
    Error(_): stop "fake open failed"
  end
  snap_state = CounterState(count: 42, hovered: "inc", width: 460, height: 320)
  assert win.present(render_counter(win, snap_state)) == Ok(Unit)
  png = case win.render_png
    Ok(b): b
    Error(_): stop "png failed"
  end
  png_sig = Bytes.from_hex("89504e470d0a1a0a") or stop "sig"
  assert png.slice(0, 8) == png_sig
  assert png.size > 500
  win.close
end
