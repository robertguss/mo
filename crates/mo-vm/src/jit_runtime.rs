#![forbid(unsafe_code)]

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, OnceLock};

use mo_bytecode::{ErrorKind, TypeKind, VerifiedBytecode};
use mo_def::limits::{MO_LIMIT_NESTING_DEPTH, MO_LIMIT_PROCESS_REDUCTIONS};
use mo_heap::{HeapObj, InlinePayload, Value};
use mo_jit::{
    CompiledJitImage, JitError, JitExit, JitHelperTable, ScalarKind, Trap, UnwindKind,
    frame_size_bytes as jit_frame_size_bytes,
};

use crate::decode::LeafIntOp;
use crate::scheduler::StepOutcome;
use crate::{ControlledOutcome, ExecCtx, Frame, RegState, frame_size_bytes};

const MAX_NATIVE_STACK_BYTES: usize = 128 * 1024;
const FAST_FRAME_NATIVE_BYTES: usize = 1024;
const MAX_NATIVE_FAST_DEPTH: i64 = (MAX_NATIVE_STACK_BYTES / FAST_FRAME_NATIVE_BYTES) as i64;
const TRAP_STEP_SENTINEL: i64 = -(JitExit::Trap as i64) - 1;

const _: () = assert!(jit_frame_size_bytes(0) == frame_size_bytes(0));
const _: () = assert!(jit_frame_size_bytes(17) == frame_size_bytes(17));

pub(crate) type NativeCode = Arc<OnceLock<Result<Option<CompiledJitImage>, Arc<JitError>>>>;

pub(crate) fn compile_lazy(
    file: &VerifiedBytecode,
) -> Result<Option<CompiledJitImage>, Arc<JitError>> {
    match CompiledJitImage::new_lazy(file.clone()) {
        Ok(image) => Ok(Some(image)),
        Err(e) => Err(Arc::new(e)),
    }
}

pub(crate) fn compile_eager(
    file: &VerifiedBytecode,
) -> Result<Option<CompiledJitImage>, Arc<JitError>> {
    match CompiledJitImage::compile(file) {
        Ok(image) if image.compiled_functions() == 0 => Ok(None),
        Ok(image) => Ok(Some(image)),
        Err(JitError::TooManyFunctions(_) | JitError::CodeBudgetExceeded(_)) => Ok(None),
        Err(JitError::Lowering(e)) if e.kind == ErrorKind::Limit => Ok(None),
        Err(e) => Err(Arc::new(e)),
    }
}

struct UnwindFrame {
    function: u32,
    pc: u32,
    frame_bytes: usize,
    call_dst: u32,
    call_resume_pc: u32,
    regs: Vec<(u32, u64)>,
}

struct State<'s, 'a, 'k, 'f> {
    exec: &'s mut ExecCtx<'a, 'k, 'f>,
    base: usize,
    credit: i64,
    native_frame_bytes: usize,
    base_depth: usize,
    outcome: Option<StepOutcome>,
    panic: Option<Box<dyn Any + Send + 'static>>,
    unwind_kind: Option<UnwindKind>,
    unwind_rem: i64,
    unwind_frames: Vec<UnwindFrame>,
}

#[inline]
fn extract_scalar_bits(val: &Value, kind: ScalarKind) -> u64 {
    match kind {
        ScalarKind::Unit => 0,
        ScalarKind::Bool => u64::from(val.as_bool()),
        ScalarKind::Byte => u64::from(val.as_byte()),
        ScalarKind::Char => u64::from(u32::from(val.as_char())),
        ScalarKind::Int => val.as_int() as u64,
        ScalarKind::Float => val.as_float().to_bits(),
        ScalarKind::Time => val.as_time() as u64,
        ScalarKind::Duration => val.as_duration() as u64,
        ScalarKind::ChoiceTag => u64::from(val.as_tag()),
    }
}

#[inline]
fn decode_scalar_value(kind: ScalarKind, bits: u64) -> Option<Value> {
    match kind {
        ScalarKind::Unit => Some(Value::Unit),
        ScalarKind::Bool => Some(Value::Bool(bits != 0)),
        ScalarKind::Byte => Some(Value::Byte(bits as u8)),
        ScalarKind::Char => char::from_u32(bits as u32).map(Value::Char),
        ScalarKind::Int => Some(Value::Int(bits as i64)),
        ScalarKind::Float => Some(Value::Float(f64::from_bits(bits))),
        ScalarKind::Time => Some(Value::Time(bits as i64)),
        ScalarKind::Duration => Some(Value::Duration(bits as i64)),
        ScalarKind::ChoiceTag => Some(Value::inline_choice(bits as u32, InlinePayload::Empty)),
    }
}

#[inline]
fn decode_inline_payload(kind: ScalarKind, bits: u64) -> Option<InlinePayload> {
    match kind {
        ScalarKind::Unit => Some(InlinePayload::Unit),
        ScalarKind::Bool => Some(InlinePayload::Bool(bits != 0)),
        ScalarKind::Byte => Some(InlinePayload::Byte(bits as u8)),
        ScalarKind::Char => char::from_u32(bits as u32).map(InlinePayload::Char),
        ScalarKind::Int => Some(InlinePayload::Int(bits as i64)),
        ScalarKind::Float => Some(InlinePayload::Float(f64::from_bits(bits))),
        ScalarKind::Time => Some(InlinePayload::Time(bits as i64)),
        ScalarKind::Duration => Some(InlinePayload::Duration(bits as i64)),
        ScalarKind::ChoiceTag => Some(InlinePayload::Tag(bits as u32)),
    }
}

#[inline]
fn scalar_kind_for(kind: TypeKind) -> Option<ScalarKind> {
    match kind {
        TypeKind::Unit => Some(ScalarKind::Unit),
        TypeKind::Bool => Some(ScalarKind::Bool),
        TypeKind::Byte => Some(ScalarKind::Byte),
        TypeKind::Char => Some(ScalarKind::Char),
        TypeKind::Int => Some(ScalarKind::Int),
        TypeKind::Float => Some(ScalarKind::Float),
        TypeKind::Time => Some(ScalarKind::Time),
        TypeKind::Duration => Some(ScalarKind::Duration),
        TypeKind::Choice => Some(ScalarKind::ChoiceTag),
        _ => None,
    }
}

impl State<'_, '_, '_, '_> {
    const HELPERS: JitHelperTable<Self> = JitHelperTable {
        load: Self::load,
        spill4: Self::spill4,
        leave: Self::leave,
        trap: Self::trap,
        oom: Self::oom,
        step: Self::step,
        credit: Self::credit,
        case_tag: Self::case_tag,
        rem_float: Self::rem_float,
        ref_ops4: Self::ref_ops4,
        const_ref: Self::const_ref,
        case_field_scalar: Self::case_field_scalar,
        case_field_ref: Self::case_field_ref,
        field_scalar: Self::field_scalar,
        field_ref: Self::field_ref,
        make_case_empty_ref: Self::make_case_empty_ref,
        make_case_inline: Self::make_case_inline,
        make_case_boxed_scalars: Self::make_case_boxed_scalars,
        set_has_int_call: Self::set_has_int_call,
        set_add_int: Self::set_add_int,
        list_append_int: Self::list_append_int,
        list_get_int: Self::list_get_int,
        list_get_ref: Self::list_get_ref,
        list_size: Self::list_size,
        map_size: Self::map_size,
        map_get_int: Self::map_get_int,
        map_set_int: Self::map_set_int,
        map_update_int_leaf: Self::map_update_int_leaf,
        text_byte_count: Self::text_byte_count,
        text_trim: Self::text_trim,
        text_ascii_case: Self::text_ascii_case,
        text_replace: Self::text_replace,
        text_words: Self::text_words,
        fast_depth_left: Self::fast_depth_left,
        fast_stack_left: Self::fast_stack_left,
        unwind_start: Self::unwind_start,
        unwind_caller: Self::unwind_caller,
        unwind_reg: Self::unwind_reg,
        unwind_finish: Self::unwind_finish,
    };

    #[inline]
    fn guard<T>(&mut self, fallback: T, f: impl FnOnce(&mut Self) -> T) -> T {
        if self.panic.is_some() {
            return fallback;
        }
        match catch_unwind(AssertUnwindSafe(|| f(self))) {
            Ok(val) => val,
            Err(payload) => {
                self.panic = Some(payload);
                self.credit = 0;
                fallback
            }
        }
    }

    fn record_internal_stop(&mut self, reason: &str) {
        if self.outcome.is_none() {
            self.outcome = Some(self.exec.stop(reason, None, 0, None));
        }
        self.credit = 0;
    }

    fn kind_for_function(&self, function: u32, reg: u32) -> Option<TypeKind> {
        let fn_def = self.exec.file.functions.get(function as usize)?;
        let &ty = fn_def.register_types.get(reg as usize)?;
        Some(self.exec.file.types.get(ty).kind)
    }

    fn kind(&self, reg: u32) -> Option<TypeKind> {
        let frame = self.exec.cur_frame();
        self.kind_for_function(frame.function, reg)
    }

    fn leave_inner(&mut self, pc: u32, remaining: i64) {
        let steps = self.exec.steps_done;
        let clamped = if (0..=self.credit).contains(&remaining) {
            remaining
        } else {
            self.record_internal_stop("native execution budget invariant violated");
            remaining.clamp(0, self.credit)
        };
        let executed = (self.credit - clamped) as u64;
        let frame = self.exec.cur_frame();
        let end = frame.base + frame.reg_count;
        self.exec.sync_fast_state(steps, steps + executed, pc, end);
        self.credit = clamped;
    }

    fn trap_inner(&mut self, pc: u32, remaining: i64, code: u32) {
        self.leave_inner(pc, remaining);
        let reason = match Trap::from_code(code) {
            Some(Trap::IntOverflow) => "overflow: Int",
            Some(Trap::DivisionByZero) => "dividing by zero",
            Some(Trap::DurationOverflow) => "overflow: Duration",
            Some(Trap::TimeBounds) => "time outside years 1 to 9999",
            None => "native execution trap",
        };
        self.outcome = Some(self.exec.stop(reason, None, 0, None));
    }

    extern "C" fn load(&mut self, reg: u32) -> u64 {
        self.guard(0, |s| {
            let Some(kind) = s.kind(reg).and_then(scalar_kind_for) else {
                s.record_internal_stop("native load on non-scalar register");
                return 0;
            };
            let Some(val) = s.exec.stack.regs.get(s.base + reg as usize) else {
                s.record_internal_stop("native register index out of bounds");
                return 0;
            };
            extract_scalar_bits(val, kind)
        })
    }

    extern "C" fn spill4(&mut self, mut packed: u64, v0: u64, v1: u64, v2: u64, v3: u64) {
        self.guard((), |s| {
            for bits in [v0, v1, v2, v3] {
                let r = (packed & 0xffff) as u16;
                if r == u16::MAX {
                    break;
                }
                let Some(val) = s
                    .kind(u32::from(r))
                    .and_then(scalar_kind_for)
                    .and_then(|k| decode_scalar_value(k, bits))
                else {
                    s.record_internal_stop("native spill on invalid scalar value");
                    return;
                };
                let idx = s.base + usize::from(r);
                let (Some(reg_slot), Some(state_slot)) = (
                    s.exec.stack.regs.get_mut(idx),
                    s.exec.stack.states.get_mut(idx),
                ) else {
                    s.record_internal_stop("native spill index out of bounds");
                    return;
                };
                *reg_slot = val;
                *state_slot = RegState::Value;
                packed >>= 16;
            }
        });
    }

    extern "C" fn leave(&mut self, pc: u32, remaining: i64, _exit: u32) {
        self.guard((), |s| s.leave_inner(pc, remaining));
    }

    extern "C" fn trap(&mut self, pc: u32, remaining: i64, code: u32) {
        self.guard((), |s| s.trap_inner(pc, remaining, code));
    }

    extern "C" fn oom(&mut self, pc: u32, remaining: i64) {
        self.guard((), |s| {
            s.leave_inner(pc, remaining);
            s.outcome = Some(s.exec.oom());
        });
    }

    extern "C" fn step(&mut self, pc: u32, remaining: i64) -> i64 {
        self.guard(TRAP_STEP_SENTINEL, |s| {
            s.leave_inner(pc, remaining);
            let frame = s.exec.cur_frame();
            let depth = s.exec.stack.frames.len();
            let frame_bytes = frame.frame_bytes;
            let start = s.exec.steps_done;
            let outcome = match s.exec.jit_fast_primitive(pc) {
                Some(outcome) => outcome,
                None => s.exec.step_one_slow(),
            };
            s.credit -= (s.exec.steps_done - start) as i64;
            if let Some(outcome) = outcome {
                let status = match &outcome {
                    StepOutcome::Done(ControlledOutcome::Returned(_)) => JitExit::Returned,
                    StepOutcome::Done(_) => JitExit::Trap,
                    StepOutcome::Yielded => JitExit::Yielded,
                    StepOutcome::ProcessOp(_)
                    | StepOutcome::ClockSleep(_)
                    | StepOutcome::BlockingIo(_)
                    | StepOutcome::SimCall(_) => JitExit::Suspend,
                };
                s.outcome = Some(outcome);
                return -i64::from(status as u32) - 1;
            }
            s.base = s.exec.cur_frame().base;
            if s.exec.stack.frames.len() > depth {
                s.native_frame_bytes += s.exec.cur_frame().frame_bytes;
                if s.native_frame_bytes > MAX_NATIVE_STACK_BYTES
                    || depth - s.base_depth >= MO_LIMIT_NESTING_DEPTH as usize / 4
                {
                    return -i64::from(JitExit::Dispatch as u32) - 1;
                }
            } else if s.exec.stack.frames.len() < depth {
                s.native_frame_bytes = s.native_frame_bytes.saturating_sub(frame_bytes);
            }
            s.credit
        })
    }

    extern "C" fn credit(&mut self) -> i64 {
        self.guard(0, |s| s.credit)
    }

    extern "C" fn case_tag(&mut self, reg: u32) -> u32 {
        self.guard(0, |s| {
            let Some(val) = s.exec.stack.regs.get(s.base + reg as usize) else {
                s.record_internal_stop("native case_tag register out of bounds");
                return 0;
            };
            val.as_tag()
        })
    }

    extern "C" fn rem_float(&mut self, lhs: f64, rhs: f64) -> f64 {
        self.guard(f64::NAN, |_| lhs % rhs)
    }

    extern "C" fn ref_ops4(&mut self, w0: u32, w1: u32, w2: u32, w3: u32) {
        self.guard((), |s| {
            let regs = &mut s.exec.stack.regs;
            let states = &mut s.exec.stack.states;
            let base = s.base;
            for w in [w0, w1, w2, w3] {
                if w == 0 {
                    break;
                }
                match w >> 30 {
                    0 => {
                        let r0 = w & 0x7fff;
                        if r0 != 0x7fff {
                            let idx = base + r0 as usize;
                            if idx >= regs.len() || idx >= states.len() {
                                s.record_internal_stop("native ref_ops clear out of bounds");
                                return;
                            }
                            if !matches!(regs[idx], Value::Unit) {
                                regs[idx] = Value::Unit;
                            }
                            states[idx] = RegState::Undefined;
                        }
                        let r1 = (w >> 15) & 0x7fff;
                        if r1 != 0x7fff {
                            let idx = base + r1 as usize;
                            if idx >= regs.len() || idx >= states.len() {
                                s.record_internal_stop("native ref_ops clear out of bounds");
                                return;
                            }
                            if !matches!(regs[idx], Value::Unit) {
                                regs[idx] = Value::Unit;
                            }
                            states[idx] = RegState::Undefined;
                        }
                    }
                    1 => {
                        let src = base + (w & 0x7fff) as usize;
                        let dst = base + ((w >> 15) & 0x7fff) as usize;
                        if src >= regs.len() || dst >= regs.len() {
                            s.record_internal_stop("native ref_ops move out of bounds");
                            return;
                        }
                        match states[src] {
                            RegState::Owned => {
                                let val = std::mem::replace(&mut regs[src], Value::Unit);
                                states[src] = RegState::Moved;
                                regs[dst] = val;
                                states[dst] = RegState::Owned;
                            }
                            state => {
                                regs[dst] = regs[src].clone();
                                states[dst] = state;
                            }
                        }
                    }
                    2 => {
                        let src = base + (w & 0x7fff) as usize;
                        let dst = base + ((w >> 15) & 0x7fff) as usize;
                        if src >= regs.len() || dst >= regs.len() {
                            s.record_internal_stop("native ref_ops dup out of bounds");
                            return;
                        }
                        regs[dst] = regs[src].clone();
                        states[dst] = if states[src] == RegState::Value {
                            RegState::Value
                        } else {
                            RegState::Owned
                        };
                    }
                    _ => {
                        let idx = base + (w & 0x7fff) as usize;
                        if idx >= regs.len() || idx >= states.len() {
                            s.record_internal_stop("native ref_ops drop out of bounds");
                            return;
                        }
                        if states[idx] == RegState::Owned {
                            states[idx] = RegState::Moved;
                            let dropped = std::mem::replace(&mut regs[idx], Value::Unit);
                            drop(dropped);
                        }
                    }
                }
            }
        });
    }

    extern "C" fn const_ref(&mut self, dst_packed: u32, k: u32) {
        self.guard((), |s| {
            let dst = (dst_packed & 0xffff) as usize;
            let is_ref = (dst_packed >> 16) != 0;
            let d = s.base + dst;
            let Some(val) = s.exec.constants.get(k as usize).cloned() else {
                s.record_internal_stop("native constant index out of bounds");
                return;
            };
            let (Some(reg_slot), Some(state_slot)) =
                (s.exec.stack.regs.get_mut(d), s.exec.stack.states.get_mut(d))
            else {
                s.record_internal_stop("native const_ref register out of bounds");
                return;
            };
            *reg_slot = val;
            *state_slot = if is_ref {
                RegState::Borrowed
            } else {
                RegState::Value
            };
        });
    }

    extern "C" fn case_field_scalar(&mut self, src: u32, field: u32, kind: u32) -> u64 {
        self.guard(0, |s| {
            let kind = ScalarKind::from_code(kind).unwrap_or(ScalarKind::Int);
            match s.exec.stack.regs.get(s.base + src as usize) {
                Some(Value::ChoiceInline { bits, .. }) => *bits,
                Some(Value::ChoiceRef { payload, .. }) => match payload.obj() {
                    HeapObj::CaseBlock { fields, .. } => match fields.get(field as usize) {
                        Some(val) => extract_scalar_bits(val, kind),
                        None => {
                            s.record_internal_stop("native case_field_scalar index out of bounds");
                            0
                        }
                    },
                    _ => {
                        s.record_internal_stop("native case_field_scalar non-CaseBlock payload");
                        0
                    }
                },
                _ => {
                    s.record_internal_stop("native case_field_scalar non-Choice value");
                    0
                }
            }
        })
    }

    extern "C" fn case_field_ref(&mut self, dst: u32, src: u32, packed: u32) {
        self.guard((), |s| {
            let field = (packed & 0xffff) as usize;
            let dst_is_ref = (packed >> 16) != 0;
            let val = match s.exec.stack.regs.get(s.base + src as usize) {
                Some(Value::ChoiceRef { payload, .. }) => match payload.obj() {
                    HeapObj::CaseBlock { fields, .. } => match fields.get(field) {
                        Some(v) => v.clone(),
                        None => {
                            s.record_internal_stop("native case_field_ref index out of bounds");
                            return;
                        }
                    },
                    _ => Value::Ref(payload.clone()),
                },
                _ => {
                    s.record_internal_stop("native case_field_ref non-ChoiceRef value");
                    return;
                }
            };
            let d = s.base + dst as usize;
            let (Some(reg_slot), Some(state_slot)) =
                (s.exec.stack.regs.get_mut(d), s.exec.stack.states.get_mut(d))
            else {
                s.record_internal_stop("native case_field_ref dst out of bounds");
                return;
            };
            *reg_slot = val;
            *state_slot = if dst_is_ref {
                RegState::Owned
            } else {
                RegState::Value
            };
        });
    }

    extern "C" fn field_scalar(&mut self, src: u32, field: u32, kind: u32) -> u64 {
        self.guard(0, |s| {
            let kind = ScalarKind::from_code(kind).unwrap_or(ScalarKind::Int);
            let Some(obj) = s.exec.stack.regs.get(s.base + src as usize) else {
                s.record_internal_stop("native field_scalar src out of bounds");
                return 0;
            };
            let idx = field as usize;
            match obj.as_heap_ref().obj() {
                HeapObj::Record { fields, .. }
                | HeapObj::Tuple { fields, .. }
                | HeapObj::CaseBlock { fields, .. } => match fields.get(idx) {
                    Some(v) => extract_scalar_bits(v, kind),
                    None => {
                        s.record_internal_stop("native field_scalar field index out of bounds");
                        0
                    }
                },
                HeapObj::Closure { captures, .. } => match captures.get(idx) {
                    Some(v) => extract_scalar_bits(v, kind),
                    None => {
                        s.record_internal_stop("native field_scalar capture index out of bounds");
                        0
                    }
                },
                _ => {
                    s.record_internal_stop("native field_scalar on non-aggregate");
                    0
                }
            }
        })
    }

    extern "C" fn field_ref(&mut self, dst: u32, src: u32, packed: u32) {
        self.guard((), |s| {
            let field = (packed & 0xffff) as usize;
            let dst_is_ref = (packed >> 16) != 0;
            let Some(src_val) = s.exec.stack.regs.get(s.base + src as usize) else {
                s.record_internal_stop("native field_ref src out of bounds");
                return;
            };
            let val = match src_val.as_heap_ref().obj() {
                HeapObj::Record { fields, .. }
                | HeapObj::Tuple { fields, .. }
                | HeapObj::CaseBlock { fields, .. } => match fields.get(field) {
                    Some(v) => v.clone(),
                    None => {
                        s.record_internal_stop("native field_ref field index out of bounds");
                        return;
                    }
                },
                HeapObj::Closure { captures, .. } => match captures.get(field) {
                    Some(v) => v.clone(),
                    None => {
                        s.record_internal_stop("native field_ref capture index out of bounds");
                        return;
                    }
                },
                _ => {
                    s.record_internal_stop("native field_ref on non-aggregate");
                    return;
                }
            };
            let d = s.base + dst as usize;
            let (Some(reg_slot), Some(state_slot)) =
                (s.exec.stack.regs.get_mut(d), s.exec.stack.states.get_mut(d))
            else {
                s.record_internal_stop("native field_ref dst out of bounds");
                return;
            };
            *reg_slot = val;
            *state_slot = if dst_is_ref {
                RegState::Owned
            } else {
                RegState::Value
            };
        });
    }

    extern "C" fn make_case_empty_ref(&mut self, dst: u32, packed: u32) {
        self.guard((), |s| {
            let tag = packed & 0xffff;
            let dst_is_ref = (packed >> 16) != 0;
            let d = s.base + dst as usize;
            let (Some(reg_slot), Some(state_slot)) =
                (s.exec.stack.regs.get_mut(d), s.exec.stack.states.get_mut(d))
            else {
                s.record_internal_stop("native make_case_empty_ref dst out of bounds");
                return;
            };
            *reg_slot = Value::inline_choice(tag, InlinePayload::Empty);
            *state_slot = if dst_is_ref {
                RegState::Owned
            } else {
                RegState::Value
            };
        });
    }

    extern "C" fn make_case_inline(&mut self, dst: u32, packed: u32, kind: u32, bits: u64) {
        self.guard((), |s| {
            let tag = packed & 0xffff;
            let dst_is_ref = (packed >> 16) != 0;
            let kind = ScalarKind::from_code(kind).unwrap_or(ScalarKind::Int);
            let Some(payload) = decode_inline_payload(kind, bits) else {
                s.record_internal_stop("native make_case_inline invalid scalar payload");
                return;
            };
            let d = s.base + dst as usize;
            let (Some(reg_slot), Some(state_slot)) =
                (s.exec.stack.regs.get_mut(d), s.exec.stack.states.get_mut(d))
            else {
                s.record_internal_stop("native make_case_inline dst out of bounds");
                return;
            };
            *reg_slot = Value::inline_choice(tag, payload);
            *state_slot = if dst_is_ref {
                RegState::Owned
            } else {
                RegState::Value
            };
        });
    }

    extern "C" fn make_case_boxed_scalars(
        &mut self,
        dst: u32,
        layout_idx: u32,
        packed_kinds: u32,
        f0: u64,
        f1: u64,
        f2: u64,
    ) -> u32 {
        self.guard(1, |s| {
            let count = (packed_kinds & 0xf) as usize;
            if !s.exec.heap.can_alloc_fields(count) {
                return 1;
            }
            let raw = [f0, f1, f2];
            let mut fields = Vec::with_capacity(count);
            for (i, &bits) in raw.iter().take(count).enumerate() {
                let code = (packed_kinds >> (4 + i * 4)) & 0xf;
                let kind = ScalarKind::from_code(code).unwrap_or(ScalarKind::Int);
                let Some(val) = decode_scalar_value(kind, bits) else {
                    s.record_internal_stop("native make_case_boxed_scalars invalid scalar");
                    return 1;
                };
                fields.push(val);
            }
            match s
                .exec
                .heap
                .construct(&s.exec.file.types, layout_idx, fields)
            {
                Ok(val) => {
                    let d = s.base + dst as usize;
                    let (Some(reg_slot), Some(state_slot)) =
                        (s.exec.stack.regs.get_mut(d), s.exec.stack.states.get_mut(d))
                    else {
                        s.record_internal_stop("native make_case_boxed_scalars dst out of bounds");
                        return 1;
                    };
                    *reg_slot = val;
                    *state_slot = RegState::Owned;
                    0
                }
                Err(_) => 1,
            }
        })
    }

    extern "C" fn set_has_int_call(
        &mut self,
        set_reg: u32,
        elem: i64,
        callee_frame_bytes: u32,
    ) -> i32 {
        self.guard(-1, |s| {
            if callee_frame_bytes != 0 {
                let new_depth = s.exec.stack.frames.len() + 1;
                if (new_depth as u32) > s.exec.limits.call_depth
                    || s.exec
                        .stack_bytes
                        .saturating_add(callee_frame_bytes as usize)
                        > s.exec.limits.stack_size
                {
                    return -1;
                }
            }
            let Some(val) = s.exec.stack.regs.get(s.base + set_reg as usize) else {
                return -1;
            };
            let found = val.as_set().contains_int(s.exec.heap.hash_key(), elem);
            i32::from(found)
        })
    }

    extern "C" fn set_add_int(&mut self, dst: u32, set_reg: u32, elem: i64) -> u32 {
        self.guard(1, |s| {
            let si = s.base + set_reg as usize;
            let d = s.base + dst as usize;
            if si >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native set_add_int index out of bounds");
                return 1;
            }
            let mut set_val = std::mem::replace(&mut s.exec.stack.regs[si], Value::Unit);
            match s.exec.heap.set_add_int(&mut set_val, elem) {
                Ok(out) => {
                    s.exec.stack.states[si] = RegState::Moved;
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => {
                    s.exec.stack.regs[si] = set_val;
                    1
                }
            }
        })
    }

    extern "C" fn list_append_int(&mut self, dst: u32, list_reg: u32, elem: i64) -> u32 {
        self.guard(1, |s| {
            let li = s.base + list_reg as usize;
            let d = s.base + dst as usize;
            if li >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native list_append_int index out of bounds");
                return 1;
            }
            let mut list_val = std::mem::replace(&mut s.exec.stack.regs[li], Value::Unit);
            match s
                .exec
                .heap
                .list_append_copy(&mut list_val, Value::Int(elem))
            {
                Ok(out) => {
                    s.exec.stack.states[li] = RegState::Moved;
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => {
                    s.exec.stack.regs[li] = list_val;
                    1
                }
            }
        })
    }

    extern "C" fn list_get_int(&mut self, dst: u32, list_reg: u32, idx: i64) -> u32 {
        self.guard(0, |s| {
            let d = s.base + dst as usize;
            let li = s.base + list_reg as usize;
            if li >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native list_get_int index out of bounds");
                return 0;
            }
            let list = s.exec.stack.regs[li].as_list();
            if idx >= 0
                && let Some(item) = list.get(idx as usize)
            {
                let n = item.as_int();
                s.exec.stack.regs[d] = Value::inline_choice(1, InlinePayload::Int(n));
                s.exec.stack.states[d] = RegState::Value;
                1
            } else {
                s.exec.stack.regs[d] = Value::inline_choice(0, InlinePayload::Empty);
                s.exec.stack.states[d] = RegState::Value;
                0
            }
        })
    }

    extern "C" fn list_get_ref(&mut self, dst: u32, list_reg: u32, idx: i64) -> u32 {
        self.guard(0, |s| {
            let d = s.base + dst as usize;
            let li = s.base + list_reg as usize;
            if li >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native list_get_ref index out of bounds");
                return 0;
            }
            let found = {
                let list = s.exec.stack.regs[li].as_list();
                if idx >= 0 {
                    list.get(idx as usize)
                        .map(|item| item.as_heap_ref().clone())
                } else {
                    None
                }
            };
            if let Some(payload) = found {
                s.exec.stack.regs[d] = Value::ChoiceRef { tag: 1, payload };
                s.exec.stack.states[d] = RegState::Owned;
                1
            } else {
                s.exec.stack.regs[d] = Value::inline_choice(0, InlinePayload::Empty);
                s.exec.stack.states[d] = RegState::Owned;
                0
            }
        })
    }

    extern "C" fn list_size(&mut self, list_reg: u32) -> i64 {
        self.guard(0, |s| {
            let Some(val) = s.exec.stack.regs.get(s.base + list_reg as usize) else {
                s.record_internal_stop("native list_size index out of bounds");
                return 0;
            };
            val.as_list().len() as i64
        })
    }

    extern "C" fn map_size(&mut self, map_reg: u32) -> i64 {
        self.guard(0, |s| {
            let Some(val) = s.exec.stack.regs.get(s.base + map_reg as usize) else {
                s.record_internal_stop("native map_size index out of bounds");
                return 0;
            };
            val.as_map().len() as i64
        })
    }

    extern "C" fn map_get_int(&mut self, dst: u32, map_reg: u32, key: i64, _ty: u32) -> u32 {
        self.guard(0, |s| {
            let d = s.base + dst as usize;
            let mi = s.base + map_reg as usize;
            if mi >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native map_get_int index out of bounds");
                return 0;
            }
            let found = {
                let map = s.exec.stack.regs[mi].as_map();
                map.get(&s.exec.file.types, s.exec.heap.hash_key(), &Value::Int(key))
                    .map(Value::as_int)
            };
            if let Some(n) = found {
                s.exec.stack.regs[d] = Value::inline_choice(1, InlinePayload::Int(n));
                s.exec.stack.states[d] = RegState::Value;
                1
            } else {
                s.exec.stack.regs[d] = Value::inline_choice(0, InlinePayload::Empty);
                s.exec.stack.states[d] = RegState::Value;
                0
            }
        })
    }

    extern "C" fn map_set_int(&mut self, dst: u32, map_reg: u32, key: i64, val: i64) -> u32 {
        self.guard(1, |s| {
            let mi = s.base + map_reg as usize;
            let d = s.base + dst as usize;
            if mi >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native map_set_int index out of bounds");
                return 1;
            }
            let mut map_val = std::mem::replace(&mut s.exec.stack.regs[mi], Value::Unit);
            match s.exec.heap.map_set_copy(
                &s.exec.file.types,
                &mut map_val,
                Value::Int(key),
                Value::Int(val),
            ) {
                Ok(out) => {
                    s.exec.stack.states[mi] = RegState::Moved;
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => {
                    s.exec.stack.regs[mi] = map_val;
                    1
                }
            }
        })
    }

    extern "C" fn map_update_int_leaf(
        &mut self,
        _pc: u32,
        remaining: i64,
        dst: u32,
        callee: u32,
        map_reg: u32,
        key: i64,
        default: i64,
        fn_reg: u32,
    ) -> i64 {
        self.guard(-1, |s| {
            let callee_prog = s.exec.decoded.get(s.exec.file, callee as usize);
            let Some(mu) = callee_prog.map_update_leaf else {
                return -1;
            };
            let new_depth = s.exec.stack.frames.len() + 1;
            if (new_depth + 1) as u32 > s.exec.limits.call_depth {
                return -1;
            }
            let fn_idx = s.base + fn_reg as usize;
            let map_idx = s.base + map_reg as usize;
            let d = s.base + dst as usize;
            if fn_idx >= s.exec.stack.regs.len()
                || map_idx >= s.exec.stack.regs.len()
                || d >= s.exec.stack.regs.len()
            {
                return -1;
            }
            let closure_fn = match s.exec.stack.regs[fn_idx].as_heap_ref().obj() {
                HeapObj::Closure { function, .. } => *function,
                _ => return -1,
            };
            let closure_prog = s.exec.decoded.get(s.exec.file, closure_fn as usize);
            let Some((leaf_op, closure_cost)) = closure_prog.leaf_int_op else {
                return -1;
            };
            let max_cost =
                i64::from(mu.some_base_steps.max(mu.none_base_steps)) + i64::from(closure_cost);
            if remaining < max_cost
                || s.exec
                    .stack_bytes
                    .saturating_add(callee_prog.frame_bytes)
                    .saturating_add(closure_prog.frame_bytes)
                    > s.exec.limits.stack_size
            {
                return -1;
            }
            let apply = |n: i64| match leaf_op {
                LeafIntOp::Add(k) => n.checked_add(k),
                LeafIntOp::Sub(k) => n.checked_sub(k),
                LeafIntOp::Mul(k) => n.checked_mul(k),
            };
            let hit = match s.exec.heap.map_update_int_unique(
                &mut s.exec.stack.regs[map_idx],
                key,
                default,
                apply,
            ) {
                Some(Ok(hit)) => hit,
                _ => return -1,
            };
            let cost = i64::from(if hit {
                mu.some_base_steps
            } else {
                mu.none_base_steps
            }) + i64::from(closure_cost);
            let map_val = std::mem::replace(&mut s.exec.stack.regs[map_idx], Value::Unit);
            s.exec.stack.states[map_idx] = RegState::Moved;
            s.exec.stack.regs[fn_idx] = Value::Unit;
            s.exec.stack.states[fn_idx] = RegState::Moved;
            s.exec.stack.regs[d] = map_val;
            s.exec.stack.states[d] = RegState::Owned;
            remaining - cost
        })
    }

    extern "C" fn text_byte_count(&mut self, text_reg: u32) -> i64 {
        self.guard(0, |s| {
            let Some(val) = s.exec.stack.regs.get(s.base + text_reg as usize) else {
                s.record_internal_stop("native text_byte_count index out of bounds");
                return 0;
            };
            val.as_text().len() as i64
        })
    }

    extern "C" fn text_trim(&mut self, dst: u32, text_reg: u32, mode: u32) -> u32 {
        self.guard(1, |s| {
            let ti = s.base + text_reg as usize;
            let d = s.base + dst as usize;
            if ti >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native text_trim index out of bounds");
                return 1;
            }
            let mut tval = std::mem::replace(&mut s.exec.stack.regs[ti], Value::Unit);
            let (start, end) =
                mo_prim::ascii_trim_range(tval.as_text().as_bytes(), mode != 2, mode != 1);
            match s.exec.heap.text_slice(&mut tval, start, end - start) {
                Ok(out) => {
                    s.exec.stack.states[ti] = RegState::Moved;
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => {
                    s.exec.stack.regs[ti] = tval;
                    1
                }
            }
        })
    }

    extern "C" fn text_ascii_case(&mut self, dst: u32, text_reg: u32, upper: u32) -> u32 {
        self.guard(1, |s| {
            let ti = s.base + text_reg as usize;
            let d = s.base + dst as usize;
            if ti >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native text_ascii_case index out of bounds");
                return 1;
            }
            let mut tval = std::mem::replace(&mut s.exec.stack.regs[ti], Value::Unit);
            match s.exec.heap.text_ascii_case(&mut tval, upper != 0) {
                Ok(out) => {
                    s.exec.stack.states[ti] = RegState::Moved;
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => {
                    s.exec.stack.regs[ti] = tval;
                    1
                }
            }
        })
    }

    extern "C" fn text_replace(
        &mut self,
        dst: u32,
        text_reg: u32,
        pat_reg: u32,
        rep_reg: u32,
    ) -> u32 {
        self.guard(1, |s| {
            let ti = s.base + text_reg as usize;
            let pi = s.base + pat_reg as usize;
            let ri = s.base + rep_reg as usize;
            let d = s.base + dst as usize;
            if ti >= s.exec.stack.regs.len()
                || pi >= s.exec.stack.regs.len()
                || ri >= s.exec.stack.regs.len()
                || d >= s.exec.stack.regs.len()
            {
                s.record_internal_stop("native text_replace index out of bounds");
                return 1;
            }
            let pat_bytes = s.exec.stack.regs[pi].as_text().as_bytes();
            let rep_bytes = s.exec.stack.regs[ri].as_text().as_bytes();
            let (&[pb], &[rb]) = (pat_bytes, rep_bytes) else {
                return 2;
            };
            let mut tval = std::mem::replace(&mut s.exec.stack.regs[ti], Value::Unit);
            match s.exec.heap.text_replace_ascii_byte(&mut tval, pb, rb) {
                Ok(out) => {
                    s.exec.stack.states[ti] = RegState::Moved;
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => {
                    s.exec.stack.regs[ti] = tval;
                    1
                }
            }
        })
    }

    extern "C" fn text_words(&mut self, dst: u32, text_reg: u32) -> u32 {
        self.guard(1, |s| {
            let ti = s.base + text_reg as usize;
            let d = s.base + dst as usize;
            if ti >= s.exec.stack.regs.len() || d >= s.exec.stack.regs.len() {
                s.record_internal_stop("native text_words index out of bounds");
                return 1;
            }
            let text = s.exec.stack.regs[ti].as_text();
            match mo_prim::text_words_value(s.exec.heap, text) {
                Ok(out) => {
                    s.exec.stack.regs[d] = out;
                    s.exec.stack.states[d] = RegState::Owned;
                    0
                }
                Err(_) => 1,
            }
        })
    }

    extern "C" fn fast_depth_left(&mut self) -> i64 {
        self.guard(0, |s| {
            let cur = s.exec.stack.frames.len() as i64;
            let limit = i64::from(s.exec.limits.call_depth);
            let avail_bytes = MAX_NATIVE_STACK_BYTES.saturating_sub(s.native_frame_bytes);
            let native_cap =
                ((avail_bytes / FAST_FRAME_NATIVE_BYTES) as i64).min(MAX_NATIVE_FAST_DEPTH);
            (limit - cur).min(native_cap)
        })
    }

    extern "C" fn fast_stack_left(&mut self) -> i64 {
        self.guard(0, |s| {
            let used = *s.exec.stack_bytes;
            let limit = s.exec.limits.stack_size;
            if used >= limit {
                0
            } else {
                (limit - used).min(i64::MAX as usize) as i64
            }
        })
    }

    extern "C" fn unwind_start(
        &mut self,
        function: u32,
        pc: u32,
        remaining: i64,
        frame_bytes: u32,
        kind: u32,
    ) {
        self.guard((), |s| {
            s.unwind_frames.clear();
            s.unwind_kind = UnwindKind::from_code(kind);
            s.unwind_rem = remaining;
            s.unwind_frames.push(UnwindFrame {
                function,
                pc,
                frame_bytes: frame_bytes as usize,
                call_dst: 0,
                call_resume_pc: 0,
                regs: Vec::new(),
            });
        });
    }

    extern "C" fn unwind_caller(
        &mut self,
        function: u32,
        pc: u32,
        call_dst: u32,
        call_resume_pc: u32,
        frame_bytes: u32,
    ) {
        self.guard((), |s| {
            s.unwind_frames.push(UnwindFrame {
                function,
                pc,
                frame_bytes: frame_bytes as usize,
                call_dst,
                call_resume_pc,
                regs: Vec::new(),
            });
        });
    }

    extern "C" fn unwind_reg(&mut self, reg: u32, bits: u64) {
        self.guard((), |s| {
            if let Some(frame) = s.unwind_frames.last_mut() {
                frame.regs.push((reg, bits));
            }
        });
    }

    extern "C" fn unwind_finish(
        &mut self,
        outer_pc: u32,
        outer_dst: u32,
        outer_resume: u32,
    ) -> u32 {
        self.guard(JitExit::Trap as u32, |s| {
            s.exec.cur_frame_mut().pc = outer_pc;
            let mut pending_dst = outer_dst;
            let mut pending_resume = outer_resume;
            let frames = std::mem::take(&mut s.unwind_frames);
            for uf in frames.into_iter().rev() {
                let Some(fn_def) = s.exec.file.functions.get(uf.function as usize) else {
                    s.record_internal_stop("native unwind function index out of bounds");
                    return JitExit::Trap as u32;
                };
                let reg_count = fn_def.register_types.len();
                let new_base = s.exec.stack.regs.len();
                s.exec.stack.regs.resize(new_base + reg_count, Value::Unit);
                s.exec
                    .stack
                    .states
                    .resize(new_base + reg_count, RegState::Undefined);
                for (r, bits) in uf.regs {
                    let Some(val) = s
                        .kind_for_function(uf.function, r)
                        .and_then(scalar_kind_for)
                        .and_then(|k| decode_scalar_value(k, bits))
                    else {
                        s.record_internal_stop("native unwind invalid scalar register");
                        return JitExit::Trap as u32;
                    };
                    let idx = new_base + r as usize;
                    if idx >= s.exec.stack.regs.len() {
                        s.record_internal_stop("native unwind register index out of bounds");
                        return JitExit::Trap as u32;
                    }
                    s.exec.stack.regs[idx] = val;
                    s.exec.stack.states[idx] = RegState::Value;
                }
                *s.exec.stack_bytes += uf.frame_bytes;
                s.exec.stack.frames.push(Frame {
                    function: uf.function,
                    pc: uf.pc,
                    destination: pending_dst,
                    resume_pc: pending_resume,
                    resume_ip: u32::MAX,
                    frame_bytes: uf.frame_bytes,
                    base: new_base,
                    reg_count,
                });
                pending_dst = uf.call_dst;
                pending_resume = uf.call_resume_pc;
            }
            let top = s.exec.cur_frame();
            s.base = top.base;
            let top_pc = top.pc;
            let kind = s.unwind_kind.take().unwrap_or(UnwindKind::Interpret);
            let rem = s.unwind_rem;
            match kind {
                UnwindKind::Interpret => {
                    s.leave_inner(top_pc, rem);
                    JitExit::Interpret as u32
                }
                UnwindKind::DepthOrDispatch => {
                    let next_depth = s.exec.stack.frames.len() + 1;
                    if (next_depth as u32) > s.exec.limits.call_depth {
                        s.leave_inner(top_pc, rem - 1);
                        s.outcome = Some(s.exec.stop(
                            "out of stack",
                            Some("--max-depth"),
                            s.exec.limits.call_depth as usize,
                            None,
                        ));
                        JitExit::Trap as u32
                    } else {
                        s.leave_inner(top_pc, rem);
                        JitExit::Dispatch as u32
                    }
                }
                UnwindKind::StackLimit => {
                    s.leave_inner(top_pc, rem - 1);
                    s.outcome = Some(s.exec.stop(
                        "out of stack",
                        Some("--max-stack"),
                        s.exec.limits.stack_size,
                        None,
                    ));
                    JitExit::Trap as u32
                }
                UnwindKind::TrapIntOverflow => {
                    s.trap_inner(top_pc, rem, Trap::IntOverflow as u32);
                    JitExit::Trap as u32
                }
                UnwindKind::TrapDivisionByZero => {
                    s.trap_inner(top_pc, rem, Trap::DivisionByZero as u32);
                    JitExit::Trap as u32
                }
                UnwindKind::TrapDurationOverflow => {
                    s.trap_inner(top_pc, rem, Trap::DurationOverflow as u32);
                    JitExit::Trap as u32
                }
                UnwindKind::TrapTimeBounds => {
                    s.trap_inner(top_pc, rem, Trap::TimeBounds as u32);
                    JitExit::Trap as u32
                }
            }
        })
    }
}

impl ExecCtx<'_, '_, '_> {
    pub(crate) fn run_loop_jit(&mut self, jit: &CompiledJitImage) -> StepOutcome {
        if !jit.is_lazy() && jit.compiled_functions() == 0 && self.keep_running.is_none() {
            return self.run_loop_fast();
        }
        loop {
            if let Some(keep_running) = &mut self.keep_running
                && !keep_running()
            {
                return StepOutcome::Done(ControlledOutcome::Cancelled);
            }
            let budget = self.fast_slice_budget();
            if budget == 0 {
                return self.exhausted_jit_budget();
            }
            let frame = self.cur_frame();
            let (function, pc, base, frame_bytes) =
                (frame.function, frame.pc, frame.base, frame.frame_bytes);
            if !jit.can_enter(function) && !jit.record_call(function) {
                if let Some(outcome) = self.run_fast_for_jit() {
                    return outcome;
                }
                continue;
            }
            let credit = if self.keep_running.is_some() {
                budget.min(MO_LIMIT_PROCESS_REDUCTIONS)
            } else {
                budget.min(i64::MAX as u64)
            } as i64;
            let mut state = State {
                base_depth: self.stack.frames.len(),
                native_frame_bytes: frame_bytes,
                base,
                exec: self,
                credit,
                outcome: None,
                panic: None,
                unwind_kind: None,
                unwind_rem: 0,
                unwind_frames: Vec::new(),
            };
            let exit = jit.enter(function, pc, &mut state, &State::HELPERS, credit);
            if let Some(payload) = state.panic.take() {
                resume_unwind(payload);
            }
            if let Some(outcome) = state.outcome {
                return outcome;
            }
            match exit {
                JitExit::Interpret => {
                    if let Some(outcome) = self.step_one_slow() {
                        return outcome;
                    }
                }
                JitExit::Yielded if self.fast_slice_budget() == 0 => {
                    return self.exhausted_jit_budget();
                }
                JitExit::Returned | JitExit::Yielded | JitExit::Dispatch => {}
                JitExit::Suspend | JitExit::Trap => {
                    return self.stop("native execution ended without outcome", None, 0, None);
                }
            }
        }
    }

    fn exhausted_jit_budget(&self) -> StepOutcome {
        if self.work_remaining == Some(0) {
            StepOutcome::Done(ControlledOutcome::Cancelled)
        } else {
            StepOutcome::Yielded
        }
    }
}
