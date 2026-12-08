#![forbid(unsafe_code)]

use std::sync::{Arc, OnceLock};

use mo_bytecode::{BytecodeFile, ErrorKind, TypeKind};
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

const _: () = assert!(jit_frame_size_bytes(0) == frame_size_bytes(0));
const _: () = assert!(jit_frame_size_bytes(17) == frame_size_bytes(17));

pub(crate) type NativeCode = Arc<OnceLock<Result<Option<CompiledJitImage>, Arc<JitError>>>>;

pub(crate) fn compile(file: &BytecodeFile) -> Result<Option<CompiledJitImage>, Arc<JitError>> {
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
fn decode_scalar_value(kind: ScalarKind, bits: u64) -> Value {
    match kind {
        ScalarKind::Unit => Value::Unit,
        ScalarKind::Bool => Value::Bool(bits != 0),
        ScalarKind::Byte => Value::Byte(bits as u8),
        ScalarKind::Char => {
            #[expect(
                clippy::expect_used,
                reason = "verified Char operations preserve Unicode scalars"
            )]
            let ch = char::from_u32(bits as u32).expect("valid native Char");
            Value::Char(ch)
        }
        ScalarKind::Int => Value::Int(bits as i64),
        ScalarKind::Float => Value::Float(f64::from_bits(bits)),
        ScalarKind::Time => Value::Time(bits as i64),
        ScalarKind::Duration => Value::Duration(bits as i64),
        ScalarKind::ChoiceTag => Value::inline_choice(bits as u32, InlinePayload::Empty),
    }
}

#[inline]
fn decode_inline_payload(kind: ScalarKind, bits: u64) -> InlinePayload {
    match kind {
        ScalarKind::Unit => InlinePayload::Unit,
        ScalarKind::Bool => InlinePayload::Bool(bits != 0),
        ScalarKind::Byte => InlinePayload::Byte(bits as u8),
        ScalarKind::Char => {
            #[expect(
                clippy::expect_used,
                reason = "verified Char operations preserve Unicode scalars"
            )]
            let ch = char::from_u32(bits as u32).expect("valid native Char");
            InlinePayload::Char(ch)
        }
        ScalarKind::Int => InlinePayload::Int(bits as i64),
        ScalarKind::Float => InlinePayload::Float(f64::from_bits(bits)),
        ScalarKind::Time => InlinePayload::Time(bits as i64),
        ScalarKind::Duration => InlinePayload::Duration(bits as i64),
        ScalarKind::ChoiceTag => InlinePayload::Tag(bits as u32),
    }
}

#[inline]
fn scalar_kind_for(kind: TypeKind) -> ScalarKind {
    match kind {
        TypeKind::Unit => ScalarKind::Unit,
        TypeKind::Bool => ScalarKind::Bool,
        TypeKind::Byte => ScalarKind::Byte,
        TypeKind::Char => ScalarKind::Char,
        TypeKind::Int => ScalarKind::Int,
        TypeKind::Float => ScalarKind::Float,
        TypeKind::Time => ScalarKind::Time,
        TypeKind::Duration => ScalarKind::Duration,
        TypeKind::Choice => ScalarKind::ChoiceTag,
        _ => unreachable!("expected scalar register"),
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

    fn kind_for_function(&self, function: u32, reg: u32) -> TypeKind {
        let ty = self.exec.file.functions[function as usize].register_types[reg as usize];
        self.exec.file.types.get(ty).kind
    }

    fn kind(&self, reg: u32) -> TypeKind {
        let frame = self.exec.cur_frame();
        self.kind_for_function(frame.function, reg)
    }

    extern "C" fn load(&mut self, reg: u32) -> u64 {
        let val = &self.exec.stack.regs[self.base + reg as usize];
        extract_scalar_bits(val, scalar_kind_for(self.kind(reg)))
    }

    extern "C" fn spill4(&mut self, mut packed: u64, v0: u64, v1: u64, v2: u64, v3: u64) {
        let vals = [v0, v1, v2, v3];
        for bits in vals {
            let r = (packed & 0xffff) as u16;
            if r == u16::MAX {
                break;
            }
            let val = decode_scalar_value(scalar_kind_for(self.kind(u32::from(r))), bits);
            let idx = self.base + usize::from(r);
            self.exec.stack.regs[idx] = val;
            self.exec.stack.states[idx] = RegState::Value;
            packed >>= 16;
        }
    }

    extern "C" fn leave(&mut self, pc: u32, remaining: i64, _exit: u32) {
        let steps = self.exec.steps_done;
        assert!((0..=self.credit).contains(&remaining));
        let executed = (self.credit - remaining) as u64;
        let frame = self.exec.cur_frame();
        let end = frame.base + frame.reg_count;
        self.exec.sync_fast_state(steps, steps + executed, pc, end);
        self.credit = remaining;
    }

    extern "C" fn trap(&mut self, pc: u32, remaining: i64, code: u32) {
        self.leave(pc, remaining, JitExit::Trap as u32);
        let reason = match Trap::from_code(code) {
            Some(Trap::IntOverflow) => "overflow: Int",
            Some(Trap::DivisionByZero) => "dividing by zero",
            Some(Trap::DurationOverflow) => "overflow: Duration",
            Some(Trap::TimeBounds) => "time outside years 1 to 9999",
            None => unreachable!("unknown native arithmetic defect"),
        };
        self.outcome = Some(self.exec.stop(reason, None, 0, None));
    }

    extern "C" fn oom(&mut self, pc: u32, remaining: i64) {
        self.leave(pc, remaining, JitExit::Trap as u32);
        self.outcome = Some(self.exec.oom());
    }

    extern "C" fn step(&mut self, pc: u32, remaining: i64) -> i64 {
        self.leave(pc, remaining, JitExit::Dispatch as u32);
        let frame = self.exec.cur_frame();
        let depth = self.exec.stack.frames.len();
        let frame_bytes = frame.frame_bytes;
        let start = self.exec.steps_done;
        let outcome = match self.exec.jit_fast_primitive(pc) {
            Some(outcome) => outcome,
            None => self.exec.step_one_slow(),
        };
        self.credit -= (self.exec.steps_done - start) as i64;
        if let Some(outcome) = outcome {
            let status = match &outcome {
                StepOutcome::Done(ControlledOutcome::Returned(_)) => JitExit::Returned,
                StepOutcome::Done(_) => JitExit::Trap,
                StepOutcome::Yielded => JitExit::Yielded,
                StepOutcome::ProcessOp(_)
                | StepOutcome::ClockSleep(_)
                | StepOutcome::BlockingIo(_) => JitExit::Suspend,
            };
            self.outcome = Some(outcome);
            return -i64::from(status as u32) - 1;
        }
        self.base = self.exec.cur_frame().base;
        if self.exec.stack.frames.len() > depth {
            self.native_frame_bytes += self.exec.cur_frame().frame_bytes;
            if self.native_frame_bytes > MAX_NATIVE_STACK_BYTES
                || depth - self.base_depth >= MO_LIMIT_NESTING_DEPTH as usize / 4
            {
                return -i64::from(JitExit::Dispatch as u32) - 1;
            }
        } else if self.exec.stack.frames.len() < depth {
            self.native_frame_bytes -= frame_bytes;
        }
        self.credit
    }

    extern "C" fn credit(&mut self) -> i64 {
        self.credit
    }

    extern "C" fn case_tag(&mut self, reg: u32) -> u32 {
        self.exec.stack.regs[self.base + reg as usize].as_tag()
    }

    extern "C" fn rem_float(&mut self, lhs: f64, rhs: f64) -> f64 {
        lhs % rhs
    }

    extern "C" fn ref_ops4(&mut self, w0: u32, w1: u32, w2: u32, w3: u32) {
        let regs = &mut self.exec.stack.regs;
        let states = &mut self.exec.stack.states;
        let base = self.base;
        for w in [w0, w1, w2, w3] {
            if w == 0 {
                break;
            }
            match w >> 30 {
                0 => {
                    let r0 = w & 0x7fff;
                    if r0 != 0x7fff {
                        let idx = base + r0 as usize;
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                        states[idx] = RegState::Undefined;
                    }
                    let r1 = (w >> 15) & 0x7fff;
                    if r1 != 0x7fff {
                        let idx = base + r1 as usize;
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                        states[idx] = RegState::Undefined;
                    }
                }
                1 => {
                    let s = base + (w & 0x7fff) as usize;
                    let d = base + ((w >> 15) & 0x7fff) as usize;
                    match states[s] {
                        RegState::Owned => {
                            let val = std::mem::replace(&mut regs[s], Value::Unit);
                            states[s] = RegState::Moved;
                            regs[d] = val;
                            states[d] = RegState::Owned;
                        }
                        state => {
                            regs[d] = regs[s].clone();
                            states[d] = state;
                        }
                    }
                }
                2 => {
                    let s = base + (w & 0x7fff) as usize;
                    let d = base + ((w >> 15) & 0x7fff) as usize;
                    regs[d] = regs[s].clone();
                    states[d] = if states[s] == RegState::Value {
                        RegState::Value
                    } else {
                        RegState::Owned
                    };
                }
                _ => {
                    let idx = base + (w & 0x7fff) as usize;
                    if states[idx] == RegState::Owned {
                        states[idx] = RegState::Moved;
                        let dropped = std::mem::replace(&mut regs[idx], Value::Unit);
                        drop(dropped);
                    }
                }
            }
        }
    }

    extern "C" fn const_ref(&mut self, dst_packed: u32, k: u32) {
        let dst = (dst_packed & 0xffff) as usize;
        let is_ref = (dst_packed >> 16) != 0;
        let d = self.base + dst;
        self.exec.stack.regs[d] = self.exec.constants[k as usize].clone();
        self.exec.stack.states[d] = if is_ref {
            RegState::Borrowed
        } else {
            RegState::Value
        };
    }

    extern "C" fn case_field_scalar(&mut self, src: u32, field: u32, kind: u32) -> u64 {
        let kind = ScalarKind::from_code(kind).unwrap_or(ScalarKind::Int);
        match &self.exec.stack.regs[self.base + src as usize] {
            Value::ChoiceInline { bits, .. } => *bits,
            Value::ChoiceRef { payload, .. } => match payload.obj() {
                HeapObj::CaseBlock { fields, .. } => {
                    extract_scalar_bits(&fields[field as usize], kind)
                }
                _ => unreachable!("expected CaseBlock payload"),
            },
            _ => unreachable!("expected Choice value"),
        }
    }

    extern "C" fn case_field_ref(&mut self, dst: u32, src: u32, packed: u32) {
        let field = (packed & 0xffff) as usize;
        let dst_is_ref = (packed >> 16) != 0;
        let val = match &self.exec.stack.regs[self.base + src as usize] {
            Value::ChoiceRef { payload, .. } => match payload.obj() {
                HeapObj::CaseBlock { fields, .. } => fields[field].clone(),
                _ => Value::Ref(payload.clone()),
            },
            _ => unreachable!("expected ChoiceRef"),
        };
        let d = self.base + dst as usize;
        self.exec.stack.regs[d] = val;
        self.exec.stack.states[d] = if dst_is_ref {
            RegState::Owned
        } else {
            RegState::Value
        };
    }

    extern "C" fn field_scalar(&mut self, src: u32, field: u32, kind: u32) -> u64 {
        let kind = ScalarKind::from_code(kind).unwrap_or(ScalarKind::Int);
        let obj = &self.exec.stack.regs[self.base + src as usize];
        let idx = field as usize;
        match obj.as_heap_ref().obj() {
            HeapObj::Record { fields, .. }
            | HeapObj::Tuple { fields, .. }
            | HeapObj::CaseBlock { fields, .. } => extract_scalar_bits(&fields[idx], kind),
            HeapObj::Closure { captures, .. } => extract_scalar_bits(&captures[idx], kind),
            _ => unreachable!("FIELD on non-aggregate"),
        }
    }

    extern "C" fn field_ref(&mut self, dst: u32, src: u32, packed: u32) {
        let field = (packed & 0xffff) as usize;
        let dst_is_ref = (packed >> 16) != 0;
        let val = match self.exec.stack.regs[self.base + src as usize]
            .as_heap_ref()
            .obj()
        {
            HeapObj::Record { fields, .. }
            | HeapObj::Tuple { fields, .. }
            | HeapObj::CaseBlock { fields, .. } => fields[field].clone(),
            HeapObj::Closure { captures, .. } => captures[field].clone(),
            _ => unreachable!("FIELD on non-aggregate"),
        };
        let d = self.base + dst as usize;
        self.exec.stack.regs[d] = val;
        self.exec.stack.states[d] = if dst_is_ref {
            RegState::Owned
        } else {
            RegState::Value
        };
    }

    extern "C" fn make_case_empty_ref(&mut self, dst: u32, packed: u32) {
        let tag = packed & 0xffff;
        let dst_is_ref = (packed >> 16) != 0;
        let d = self.base + dst as usize;
        self.exec.stack.regs[d] = Value::inline_choice(tag, InlinePayload::Empty);
        self.exec.stack.states[d] = if dst_is_ref {
            RegState::Owned
        } else {
            RegState::Value
        };
    }

    extern "C" fn make_case_inline(&mut self, dst: u32, packed: u32, kind: u32, bits: u64) {
        let tag = packed & 0xffff;
        let dst_is_ref = (packed >> 16) != 0;
        let kind = ScalarKind::from_code(kind).unwrap_or(ScalarKind::Int);
        let d = self.base + dst as usize;
        self.exec.stack.regs[d] = Value::inline_choice(tag, decode_inline_payload(kind, bits));
        self.exec.stack.states[d] = if dst_is_ref {
            RegState::Owned
        } else {
            RegState::Value
        };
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
        let count = (packed_kinds & 0xf) as usize;
        if !self.exec.heap.can_alloc_fields(count) {
            return 1;
        }
        let raw = [f0, f1, f2];
        let mut fields = Vec::with_capacity(count);
        for (i, &bits) in raw.iter().take(count).enumerate() {
            let code = (packed_kinds >> (4 + i * 4)) & 0xf;
            let kind = ScalarKind::from_code(code).unwrap_or(ScalarKind::Int);
            fields.push(decode_scalar_value(kind, bits));
        }
        match self
            .exec
            .heap
            .construct(&self.exec.file.types, layout_idx, fields)
        {
            Ok(val) => {
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = val;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => 1,
        }
    }

    extern "C" fn set_has_int_call(
        &mut self,
        set_reg: u32,
        elem: i64,
        callee_frame_bytes: u32,
    ) -> i32 {
        if callee_frame_bytes != 0 {
            let new_depth = self.exec.stack.frames.len() + 1;
            if (new_depth as u32) > self.exec.limits.call_depth
                || self
                    .exec
                    .stack_bytes
                    .saturating_add(callee_frame_bytes as usize)
                    > self.exec.limits.stack_size
            {
                return -1;
            }
        }
        let found = self.exec.stack.regs[self.base + set_reg as usize]
            .as_set()
            .contains_int(self.exec.heap.hash_key(), elem);
        i32::from(found)
    }

    extern "C" fn set_add_int(&mut self, dst: u32, set_reg: u32, elem: i64) -> u32 {
        let si = self.base + set_reg as usize;
        let mut set_val = std::mem::replace(&mut self.exec.stack.regs[si], Value::Unit);
        match self.exec.heap.set_add_int(&mut set_val, elem) {
            Ok(out) => {
                self.exec.stack.states[si] = RegState::Moved;
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => {
                self.exec.stack.regs[si] = set_val;
                1
            }
        }
    }

    extern "C" fn list_append_int(&mut self, dst: u32, list_reg: u32, elem: i64) -> u32 {
        let li = self.base + list_reg as usize;
        let mut list_val = std::mem::replace(&mut self.exec.stack.regs[li], Value::Unit);
        match self
            .exec
            .heap
            .list_append_copy(&mut list_val, Value::Int(elem))
        {
            Ok(out) => {
                self.exec.stack.states[li] = RegState::Moved;
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => {
                self.exec.stack.regs[li] = list_val;
                1
            }
        }
    }

    extern "C" fn list_get_int(&mut self, dst: u32, list_reg: u32, idx: i64) -> u32 {
        let d = self.base + dst as usize;
        let list = self.exec.stack.regs[self.base + list_reg as usize].as_list();
        if idx >= 0
            && let Some(item) = list.get(idx as usize)
        {
            let n = item.as_int();
            self.exec.stack.regs[d] = Value::inline_choice(1, InlinePayload::Int(n));
            self.exec.stack.states[d] = RegState::Value;
            1
        } else {
            self.exec.stack.regs[d] = Value::inline_choice(0, InlinePayload::Empty);
            self.exec.stack.states[d] = RegState::Value;
            0
        }
    }

    extern "C" fn list_get_ref(&mut self, dst: u32, list_reg: u32, idx: i64) -> u32 {
        let d = self.base + dst as usize;
        let found = {
            let list = self.exec.stack.regs[self.base + list_reg as usize].as_list();
            if idx >= 0 {
                list.get(idx as usize)
                    .map(|item| item.as_heap_ref().clone())
            } else {
                None
            }
        };
        if let Some(payload) = found {
            self.exec.stack.regs[d] = Value::ChoiceRef { tag: 1, payload };
            self.exec.stack.states[d] = RegState::Owned;
            1
        } else {
            self.exec.stack.regs[d] = Value::inline_choice(0, InlinePayload::Empty);
            self.exec.stack.states[d] = RegState::Owned;
            0
        }
    }

    extern "C" fn list_size(&mut self, list_reg: u32) -> i64 {
        self.exec.stack.regs[self.base + list_reg as usize]
            .as_list()
            .len() as i64
    }

    extern "C" fn map_size(&mut self, map_reg: u32) -> i64 {
        self.exec.stack.regs[self.base + map_reg as usize]
            .as_map()
            .len() as i64
    }

    extern "C" fn map_get_int(&mut self, dst: u32, map_reg: u32, key: i64, _ty: u32) -> u32 {
        let d = self.base + dst as usize;
        let found = {
            let map = self.exec.stack.regs[self.base + map_reg as usize].as_map();
            map.get(
                &self.exec.file.types,
                self.exec.heap.hash_key(),
                &Value::Int(key),
            )
            .map(Value::as_int)
        };
        if let Some(n) = found {
            self.exec.stack.regs[d] = Value::inline_choice(1, InlinePayload::Int(n));
            self.exec.stack.states[d] = RegState::Value;
            1
        } else {
            self.exec.stack.regs[d] = Value::inline_choice(0, InlinePayload::Empty);
            self.exec.stack.states[d] = RegState::Value;
            0
        }
    }

    extern "C" fn map_set_int(&mut self, dst: u32, map_reg: u32, key: i64, val: i64) -> u32 {
        let mi = self.base + map_reg as usize;
        let mut map_val = std::mem::replace(&mut self.exec.stack.regs[mi], Value::Unit);
        match self.exec.heap.map_set_copy(
            &self.exec.file.types,
            &mut map_val,
            Value::Int(key),
            Value::Int(val),
        ) {
            Ok(out) => {
                self.exec.stack.states[mi] = RegState::Moved;
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => {
                self.exec.stack.regs[mi] = map_val;
                1
            }
        }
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
        let callee_prog = self.exec.decoded.get(self.exec.file, callee as usize);
        let Some(mu) = callee_prog.map_update_leaf else {
            return -1;
        };
        let new_depth = self.exec.stack.frames.len() + 1;
        if (new_depth + 1) as u32 > self.exec.limits.call_depth {
            return -1;
        }
        let fn_idx = self.base + fn_reg as usize;
        let closure_fn = match self.exec.stack.regs[fn_idx].as_heap_ref().obj() {
            HeapObj::Closure { function, .. } => *function,
            _ => return -1,
        };
        let closure_prog = self.exec.decoded.get(self.exec.file, closure_fn as usize);
        let Some((leaf_op, closure_cost)) = closure_prog.leaf_int_op else {
            return -1;
        };
        let max_cost =
            i64::from(mu.some_base_steps.max(mu.none_base_steps)) + i64::from(closure_cost);
        if remaining < max_cost
            || self
                .exec
                .stack_bytes
                .saturating_add(callee_prog.frame_bytes)
                .saturating_add(closure_prog.frame_bytes)
                > self.exec.limits.stack_size
        {
            return -1;
        }
        let map_idx = self.base + map_reg as usize;
        let apply = |n: i64| match leaf_op {
            LeafIntOp::Add(k) => n.checked_add(k),
            LeafIntOp::Sub(k) => n.checked_sub(k),
            LeafIntOp::Mul(k) => n.checked_mul(k),
        };
        let hit = match self.exec.heap.map_update_int_unique(
            &mut self.exec.stack.regs[map_idx],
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
        let map_val = std::mem::replace(&mut self.exec.stack.regs[map_idx], Value::Unit);
        self.exec.stack.states[map_idx] = RegState::Moved;
        self.exec.stack.regs[fn_idx] = Value::Unit;
        self.exec.stack.states[fn_idx] = RegState::Moved;
        let d = self.base + dst as usize;
        self.exec.stack.regs[d] = map_val;
        self.exec.stack.states[d] = RegState::Owned;
        remaining - cost
    }

    extern "C" fn text_byte_count(&mut self, text_reg: u32) -> i64 {
        self.exec.stack.regs[self.base + text_reg as usize]
            .as_text()
            .len() as i64
    }

    extern "C" fn text_trim(&mut self, dst: u32, text_reg: u32, mode: u32) -> u32 {
        let ti = self.base + text_reg as usize;
        let mut tval = std::mem::replace(&mut self.exec.stack.regs[ti], Value::Unit);
        let (start, end) =
            mo_prim::ascii_trim_range(tval.as_text().as_bytes(), mode != 2, mode != 1);
        match self.exec.heap.text_slice(&mut tval, start, end - start) {
            Ok(out) => {
                self.exec.stack.states[ti] = RegState::Moved;
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => {
                self.exec.stack.regs[ti] = tval;
                1
            }
        }
    }

    extern "C" fn text_ascii_case(&mut self, dst: u32, text_reg: u32, upper: u32) -> u32 {
        let ti = self.base + text_reg as usize;
        let mut tval = std::mem::replace(&mut self.exec.stack.regs[ti], Value::Unit);
        match self.exec.heap.text_ascii_case(&mut tval, upper != 0) {
            Ok(out) => {
                self.exec.stack.states[ti] = RegState::Moved;
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => {
                self.exec.stack.regs[ti] = tval;
                1
            }
        }
    }

    extern "C" fn text_replace(
        &mut self,
        dst: u32,
        text_reg: u32,
        pat_reg: u32,
        rep_reg: u32,
    ) -> u32 {
        let pat_bytes = self.exec.stack.regs[self.base + pat_reg as usize]
            .as_text()
            .as_bytes();
        let rep_bytes = self.exec.stack.regs[self.base + rep_reg as usize]
            .as_text()
            .as_bytes();
        let (&[pb], &[rb]) = (pat_bytes, rep_bytes) else {
            return 2;
        };
        let ti = self.base + text_reg as usize;
        let mut tval = std::mem::replace(&mut self.exec.stack.regs[ti], Value::Unit);
        match self.exec.heap.text_replace_ascii_byte(&mut tval, pb, rb) {
            Ok(out) => {
                self.exec.stack.states[ti] = RegState::Moved;
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => {
                self.exec.stack.regs[ti] = tval;
                1
            }
        }
    }

    extern "C" fn text_words(&mut self, dst: u32, text_reg: u32) -> u32 {
        let s = self.exec.stack.regs[self.base + text_reg as usize].as_text();
        match mo_prim::text_words_value(self.exec.heap, s) {
            Ok(out) => {
                let d = self.base + dst as usize;
                self.exec.stack.regs[d] = out;
                self.exec.stack.states[d] = RegState::Owned;
                0
            }
            Err(_) => 1,
        }
    }

    extern "C" fn fast_depth_left(&mut self) -> i64 {
        let cur = self.exec.stack.frames.len() as i64;
        let limit = i64::from(self.exec.limits.call_depth);
        let avail_bytes = MAX_NATIVE_STACK_BYTES.saturating_sub(self.native_frame_bytes);
        let native_cap =
            ((avail_bytes / FAST_FRAME_NATIVE_BYTES) as i64).min(MAX_NATIVE_FAST_DEPTH);
        (limit - cur).min(native_cap)
    }

    extern "C" fn fast_stack_left(&mut self) -> i64 {
        let used = *self.exec.stack_bytes;
        let limit = self.exec.limits.stack_size;
        if used >= limit {
            0
        } else {
            (limit - used).min(i64::MAX as usize) as i64
        }
    }

    extern "C" fn unwind_start(
        &mut self,
        function: u32,
        pc: u32,
        remaining: i64,
        frame_bytes: u32,
        kind: u32,
    ) {
        self.unwind_frames.clear();
        self.unwind_kind = UnwindKind::from_code(kind);
        self.unwind_rem = remaining;
        self.unwind_frames.push(UnwindFrame {
            function,
            pc,
            frame_bytes: frame_bytes as usize,
            call_dst: 0,
            call_resume_pc: 0,
            regs: Vec::new(),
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
        self.unwind_frames.push(UnwindFrame {
            function,
            pc,
            frame_bytes: frame_bytes as usize,
            call_dst,
            call_resume_pc,
            regs: Vec::new(),
        });
    }

    extern "C" fn unwind_reg(&mut self, reg: u32, bits: u64) {
        if let Some(frame) = self.unwind_frames.last_mut() {
            frame.regs.push((reg, bits));
        }
    }

    extern "C" fn unwind_finish(
        &mut self,
        outer_pc: u32,
        outer_dst: u32,
        outer_resume: u32,
    ) -> u32 {
        self.exec.cur_frame_mut().pc = outer_pc;
        let mut pending_dst = outer_dst;
        let mut pending_resume = outer_resume;
        let frames = std::mem::take(&mut self.unwind_frames);
        for uf in frames.into_iter().rev() {
            let fn_def = &self.exec.file.functions[uf.function as usize];
            let reg_count = fn_def.register_types.len();
            let new_base = self.exec.stack.regs.len();
            self.exec
                .stack
                .regs
                .resize(new_base + reg_count, Value::Unit);
            self.exec
                .stack
                .states
                .resize(new_base + reg_count, RegState::Undefined);
            for (r, bits) in uf.regs {
                let kind = scalar_kind_for(self.kind_for_function(uf.function, r));
                let idx = new_base + r as usize;
                self.exec.stack.regs[idx] = decode_scalar_value(kind, bits);
                self.exec.stack.states[idx] = RegState::Value;
            }
            *self.exec.stack_bytes += uf.frame_bytes;
            self.exec.stack.frames.push(Frame {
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
        let top = self.exec.cur_frame();
        self.base = top.base;
        let top_pc = top.pc;
        let kind = self.unwind_kind.take().unwrap_or(UnwindKind::Interpret);
        let rem = self.unwind_rem;
        match kind {
            UnwindKind::Interpret => {
                self.leave(top_pc, rem, JitExit::Interpret as u32);
                JitExit::Interpret as u32
            }
            UnwindKind::DepthOrDispatch => {
                let next_depth = self.exec.stack.frames.len() + 1;
                if (next_depth as u32) > self.exec.limits.call_depth {
                    self.leave(top_pc, rem - 1, JitExit::Trap as u32);
                    self.outcome = Some(self.exec.stop(
                        "out of stack",
                        Some("--max-depth"),
                        self.exec.limits.call_depth as usize,
                        None,
                    ));
                    JitExit::Trap as u32
                } else {
                    self.leave(top_pc, rem, JitExit::Dispatch as u32);
                    JitExit::Dispatch as u32
                }
            }
            UnwindKind::StackLimit => {
                self.leave(top_pc, rem - 1, JitExit::Trap as u32);
                self.outcome = Some(self.exec.stop(
                    "out of stack",
                    Some("--max-stack"),
                    self.exec.limits.stack_size,
                    None,
                ));
                JitExit::Trap as u32
            }
            UnwindKind::TrapIntOverflow => {
                self.trap(top_pc, rem, Trap::IntOverflow as u32);
                JitExit::Trap as u32
            }
            UnwindKind::TrapDivisionByZero => {
                self.trap(top_pc, rem, Trap::DivisionByZero as u32);
                JitExit::Trap as u32
            }
            UnwindKind::TrapDurationOverflow => {
                self.trap(top_pc, rem, Trap::DurationOverflow as u32);
                JitExit::Trap as u32
            }
            UnwindKind::TrapTimeBounds => {
                self.trap(top_pc, rem, Trap::TimeBounds as u32);
                JitExit::Trap as u32
            }
        }
    }
}

impl ExecCtx<'_, '_, '_> {
    pub(crate) fn run_loop_jit(&mut self, jit: &CompiledJitImage) -> StepOutcome {
        if jit.compiled_functions() == 0 && self.keep_running.is_none() {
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
            let credit = if self.keep_running.is_some() {
                budget.min(MO_LIMIT_PROCESS_REDUCTIONS)
            } else {
                budget.min(i64::MAX as u64)
            } as i64;
            let frame = self.cur_frame();
            let (function, pc, base, frame_bytes) =
                (frame.function, frame.pc, frame.base, frame.frame_bytes);
            if !jit.can_enter(function) {
                if let Some(outcome) = self.step_one_slow() {
                    return outcome;
                }
                continue;
            }
            let mut state = State {
                base_depth: self.stack.frames.len(),
                native_frame_bytes: frame_bytes,
                base,
                exec: self,
                credit,
                outcome: None,
                unwind_kind: None,
                unwind_rem: 0,
                unwind_frames: Vec::new(),
            };
            let exit = jit.enter(function, pc, &mut state, &State::HELPERS, credit);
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
                    unreachable!("missing native execution outcome");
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
