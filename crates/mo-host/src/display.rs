use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_DRAW_STREAM_BYTES, MO_LIMIT_OPEN_WINDOWS, MO_LIMIT_VALUE_BYTES, MO_LIMIT_WINDOW_DIM,
    MO_LIMIT_WINDOW_EVENTS_BATCH,
};
use mo_gui::{CursorKind, DisplayManager, GuiWindowId};
use mo_heap::{Heap, Value};

use crate::HostError;
use crate::files_common::find_case_tag;

pub(crate) enum DisplayCap {
    Real {
        manager: Rc<RefCell<DisplayManager>>,
    },
    Fake {
        manager: Rc<RefCell<DisplayManager>>,
        scripted_events: Vec<Vec<u8>>,
    },
}

struct WindowCapInner {
    manager: Rc<RefCell<DisplayManager>>,
    id: GuiWindowId,
    open_windows: Rc<Cell<u32>>,
    closed: bool,
}

impl Drop for WindowCapInner {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self.manager.borrow_mut().close_window(self.id);
            let cur = self.open_windows.get();
            debug_assert!(cur != 0);
            self.open_windows.set(cur.saturating_sub(1));
        }
    }
}

pub(crate) struct WindowCap {
    inner: RefCell<WindowCapInner>,
}

impl WindowCap {
    fn close(&self) {
        let mut inner = self.inner.borrow_mut();
        if !inner.closed {
            inner.closed = true;
            let _ = inner.manager.borrow_mut().close_window(inner.id);
            let cur = inner.open_windows.get();
            debug_assert!(cur != 0);
            inner.open_windows.set(cur.saturating_sub(1));
        }
    }
}

pub(crate) fn make_real_display(
    heap: &Heap,
    ty: u32,
    manager: Rc<RefCell<DisplayManager>>,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::Display,
        ty,
        Rc::new(DisplayCap::Real { manager }),
    )?)
}

pub(crate) fn display_fake(
    heap: &Heap,
    ty: u32,
    events_list: &Value,
    manager: Rc<RefCell<DisplayManager>>,
) -> Result<Value, HostError> {
    let items = events_list.as_list();
    let mut scripted_events = Vec::with_capacity(items.len());
    for item in items.iter() {
        scripted_events.push(item.as_bytes().to_vec());
    }
    Ok(heap.alloc_capability(
        Capability::Display,
        ty,
        Rc::new(DisplayCap::Fake {
            manager,
            scripted_events,
        }),
    )?)
}

fn make_result_ok(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    val: Value,
) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    Ok(heap.make_case(types, result_ty, ok_tag, vec![val])?)
}

fn make_result_err(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    msg: impl Into<String>,
) -> Result<Value, HostError> {
    let err_tag = find_case_tag(types, result_ty, "Error");
    let text_val = heap.alloc_text(msg.into())?;
    Ok(heap.make_case(types, result_ty, err_tag, vec![text_val])?)
}

pub(crate) fn call_display(
    heap: &Heap,
    types: &TypeTable,
    manager: &Rc<RefCell<DisplayManager>>,
    open_windows: &Rc<Cell<u32>>,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    match op {
        HostOpId::DisplayFakeRaw => display_fake(heap, result_ty, &args[0], Rc::clone(manager)),
        HostOpId::DisplayOpenRaw => {
            if u64::from(open_windows.get()) >= MO_LIMIT_OPEN_WINDOWS {
                return Err(HostError::Bug {
                    reason: "too many windows open at once",
                    detail: None,
                });
            }
            let disp = crate::downcast_cap::<DisplayCap>(&args[0], "Display capability");
            let title = args[1].as_text().to_string();
            let width = args[2].as_int();
            let height = args[3].as_int();
            let min_width = args[4].as_int();
            let min_height = args[5].as_int();
            let resizable = args[6].as_bool();
            let max_dim = i64::try_from(MO_LIMIT_WINDOW_DIM).unwrap_or(i64::MAX);
            if width <= 0 || width > max_dim || height <= 0 || height > max_dim {
                return make_result_err(
                    heap,
                    types,
                    result_ty,
                    format!("invalid window size {width}x{height}"),
                );
            }
            if min_width < 0 || min_width > max_dim || min_height < 0 || min_height > max_dim {
                return make_result_err(
                    heap,
                    types,
                    result_ty,
                    format!("invalid minimum window size {min_width}x{min_height}"),
                );
            }
            let (is_fake, win_mgr, scripted) = match disp {
                DisplayCap::Real { manager } => (false, Rc::clone(manager), Vec::new()),
                DisplayCap::Fake {
                    manager,
                    scripted_events,
                } => (true, Rc::clone(manager), scripted_events.clone()),
            };
            let gui_id = match win_mgr.borrow_mut().open_window(
                is_fake, title, width, height, min_width, min_height, resizable, scripted,
            ) {
                Ok(id) => id,
                Err(e) => return make_result_err(heap, types, result_ty, e.to_string()),
            };
            open_windows.set(open_windows.get().saturating_add(1));
            let ok_tag = find_case_tag(types, result_ty, "Ok");
            let win_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
            let cap = WindowCap {
                inner: RefCell::new(WindowCapInner {
                    manager: win_mgr,
                    id: gui_id,
                    open_windows: Rc::clone(open_windows),
                    closed: false,
                }),
            };
            let win_val = heap.alloc_capability(Capability::Window, win_ty, Rc::new(cap))?;
            Ok(heap.make_case(types, result_ty, ok_tag, vec![win_val])?)
        }
        HostOpId::DisplayPresentRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let stream = args[1].as_bytes();
            if (stream.len() as u64) > MO_LIMIT_DRAW_STREAM_BYTES {
                return Err(HostError::Bug {
                    reason: "draw stream exceeds size limit",
                    detail: None,
                });
            }
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let res = inner.manager.borrow_mut().present(inner.id, stream);
            match res {
                Ok(()) => make_result_ok(heap, types, result_ty, Value::Unit),
                Err(e) => make_result_err(heap, types, result_ty, e.to_string()),
            }
        }
        HostOpId::DisplayPollEventsRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let timeout_us = args[1].as_duration();
            if timeout_us < 0 {
                return Err(HostError::Bug {
                    reason: "negative display poll duration",
                    detail: None,
                });
            }
            let timeout = Duration::from_micros(u64::try_from(timeout_us).unwrap_or(0));
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let events = match inner.manager.borrow_mut().poll_events(inner.id, timeout) {
                Ok(evs) => evs,
                Err(e) => return make_result_err(heap, types, result_ty, e.to_string()),
            };
            let max_batch = usize::try_from(MO_LIMIT_WINDOW_EVENTS_BATCH).unwrap_or(256);
            let mut out = VecDeque::with_capacity(events.len().min(max_batch));
            let mut total_bytes: u64 = 0;
            for ev in events.into_iter().take(max_batch) {
                total_bytes = total_bytes.saturating_add(ev.len() as u64);
                if total_bytes > MO_LIMIT_VALUE_BYTES {
                    return Err(HostError::OutOfMemory {
                        value_bytes_limit: true,
                    });
                }
                out.push_back(heap.alloc_bytes(ev)?);
            }
            let list_val = heap.alloc_list(out)?;
            make_result_ok(heap, types, result_ty, list_val)
        }
        HostOpId::DisplaySize => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let inner = win.inner.borrow();
            let (w, h) = if inner.closed {
                (0, 0)
            } else {
                inner.manager.borrow().size(inner.id).unwrap_or((0, 0))
            };
            #[expect(
                clippy::expect_used,
                reason = "verified bytecode guarantees Display.size tuple layout exists"
            )]
            let layout = types
                .find_tuple_layout(result_ty)
                .expect("Display.size tuple layout must exist");
            Ok(heap.construct(
                types,
                layout,
                vec![Value::Int(i64::from(w)), Value::Int(i64::from(h))],
            )?)
        }
        HostOpId::DisplayScaleFactor => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let inner = win.inner.borrow();
            let scale = if inner.closed {
                1.0
            } else {
                inner.manager.borrow().scale_factor(inner.id).unwrap_or(1.0)
            };
            Ok(Value::Float(f64::from(scale)))
        }
        HostOpId::DisplaySetTitle => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let title = args[1].as_text();
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let res = inner.manager.borrow_mut().set_title(inner.id, title);
            match res {
                Ok(()) => make_result_ok(heap, types, result_ty, Value::Unit),
                Err(e) => make_result_err(heap, types, result_ty, e.to_string()),
            }
        }
        HostOpId::DisplaySetCursorRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let raw = args[1].as_int();
            let Some(kind) = CursorKind::from_i64(raw) else {
                return make_result_err(
                    heap,
                    types,
                    result_ty,
                    format!("unknown cursor code {raw}"),
                );
            };
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let res = inner.manager.borrow_mut().set_cursor(inner.id, kind);
            match res {
                Ok(()) => make_result_ok(heap, types, result_ty, Value::Unit),
                Err(e) => make_result_err(heap, types, result_ty, e.to_string()),
            }
        }
        HostOpId::DisplayMeasureTextRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let text = args[1].as_text();
            let font_size = args[2].as_float() as f32;
            let bold = args[3].as_bool();
            let italic = args[4].as_bool();
            let monospace = args[5].as_bool();
            let inner = win.inner.borrow();
            let (tw, th) = if inner.closed {
                (0.0, 0.0)
            } else {
                inner
                    .manager
                    .borrow_mut()
                    .measure_text(inner.id, text, font_size, bold, italic, monospace)
                    .unwrap_or((0.0, 0.0))
            };
            #[expect(
                clippy::expect_used,
                reason = "verified bytecode guarantees Display.measure_text tuple layout exists"
            )]
            let layout = types
                .find_tuple_layout(result_ty)
                .expect("Display.measure_text tuple layout must exist");
            Ok(heap.construct(
                types,
                layout,
                vec![Value::Float(f64::from(tw)), Value::Float(f64::from(th))],
            )?)
        }
        HostOpId::DisplayClipboardGetRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let res = inner.manager.borrow_mut().clipboard_get(inner.id);
            match res {
                Ok(text) => {
                    let val = heap.alloc_text(text)?;
                    make_result_ok(heap, types, result_ty, val)
                }
                Err(e) => make_result_err(heap, types, result_ty, e.to_string()),
            }
        }
        HostOpId::DisplayClipboardSetRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let text = args[1].as_text();
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let res = inner.manager.borrow_mut().clipboard_set(inner.id, text);
            match res {
                Ok(()) => make_result_ok(heap, types, result_ty, Value::Unit),
                Err(e) => make_result_err(heap, types, result_ty, e.to_string()),
            }
        }
        HostOpId::DisplayClose => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            win.close();
            Ok(Value::Unit)
        }
        HostOpId::DisplayRenderPngRaw => {
            let win = crate::downcast_cap::<WindowCap>(&args[0], "Display.Window capability");
            let inner = win.inner.borrow();
            if inner.closed {
                return make_result_err(heap, types, result_ty, "closed: window has been closed");
            }
            let res = inner.manager.borrow_mut().render_png(inner.id);
            match res {
                Ok(png) => {
                    if (png.len() as u64) > MO_LIMIT_VALUE_BYTES {
                        return Err(HostError::OutOfMemory {
                            value_bytes_limit: true,
                        });
                    }
                    let val = heap.alloc_bytes(png)?;
                    make_result_ok(heap, types, result_ty, val)
                }
                Err(e) => make_result_err(heap, types, result_ty, e.to_string()),
            }
        }
        _ => Err(HostError::Bug {
            reason: "unexpected host operation routed to display",
            detail: None,
        }),
    }
}
