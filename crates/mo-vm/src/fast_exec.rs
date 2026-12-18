#![forbid(unsafe_code)]

use mo_bytecode::CaseShape;
#[cfg(feature = "jit")]
use mo_def::limits::MO_LIMIT_PROCESS_REDUCTIONS;
use mo_heap::hash::inline_payload_to_value;
use mo_heap::{HeapObj, InlinePayload, Value};

use crate::decode::{CmpOp, DecodedFunction, FastOp, LeafIntOp, MoveKind, ParamCopy};
use crate::scheduler::StepOutcome;
use crate::{ControlledOutcome, ExecCtx, Frame, RegState};

impl ExecCtx<'_, '_, '_> {
    #[inline]
    pub(crate) fn sync_fast_state(
        &mut self,
        start_steps: u64,
        steps: u64,
        pc: u32,
        top_end: usize,
    ) {
        let done = steps - start_steps;
        self.steps_done = steps;
        if let Some(w) = &mut self.work_remaining {
            *w -= done;
        }
        if let Some(r) = &mut self.reductions_left {
            *r -= done;
        }
        self.stack.regs.truncate(top_end);
        self.stack.states.truncate(top_end);
        self.cur_frame_mut().pc = pc;
    }

    #[inline]
    pub(crate) fn fast_slice_budget(&self) -> u64 {
        match (self.work_remaining, self.reductions_left) {
            (Some(w), Some(r)) => w.min(r),
            (Some(w), None) => w,
            (None, Some(r)) => r,
            (None, None) => u64::MAX,
        }
    }

    #[inline]
    fn fast_move_int(regs: &mut [Value], states: &mut [RegState], base: usize, dst: u16, src: u16) {
        let v = regs[base + usize::from(src)].as_int();
        let d = base + usize::from(dst);
        regs[d] = Value::Int(v);
        states[d] = RegState::Value;
    }

    #[inline]
    fn fast_move_ref(regs: &mut [Value], states: &mut [RegState], base: usize, dst: u16, src: u16) {
        let s = base + usize::from(src);
        let d = base + usize::from(dst);
        if states[s] == RegState::Borrowed {
            regs[d] = regs[s].clone();
            states[d] = RegState::Borrowed;
        } else {
            let val = std::mem::replace(&mut regs[s], Value::Unit);
            states[s] = RegState::Moved;
            regs[d] = val;
            states[d] = RegState::Owned;
        }
    }

    #[inline]
    fn fast_move_val(regs: &mut [Value], states: &mut [RegState], base: usize, dst: u16, src: u16) {
        let s = base + usize::from(src);
        let d = base + usize::from(dst);
        regs[d] = regs[s].clone();
        states[d] = RegState::Value;
    }

    #[inline]
    fn fast_move_kind(
        regs: &mut [Value],
        states: &mut [RegState],
        base: usize,
        dst: u16,
        src: u16,
        kind: MoveKind,
    ) {
        match kind {
            MoveKind::Int => Self::fast_move_int(regs, states, base, dst, src),
            MoveKind::Val => Self::fast_move_val(regs, states, base, dst, src),
            MoveKind::Ref => Self::fast_move_ref(regs, states, base, dst, src),
        }
    }

    #[inline]
    fn fast_copy_params(
        regs: &mut [Value],
        states: &mut [RegState],
        base: usize,
        new_base: usize,
        arg_regs: &[u32],
        param_copy: &[ParamCopy],
    ) {
        for (i, (&reg, &kind)) in arg_regs.iter().zip(param_copy).enumerate() {
            let r = base + reg as usize;
            let dst = new_base + i;
            match kind {
                ParamCopy::Int => {
                    regs[dst] = Value::Int(regs[r].as_int());
                    states[dst] = RegState::Value;
                }
                ParamCopy::Bool => {
                    regs[dst] = Value::Bool(regs[r].as_bool());
                    states[dst] = RegState::Value;
                }
                ParamCopy::OwnedRef => {
                    regs[dst] = std::mem::replace(&mut regs[r], Value::Unit);
                    states[r] = RegState::Moved;
                    states[dst] = RegState::Owned;
                }
                ParamCopy::BorrowedRef => {
                    regs[dst] = regs[r].clone();
                    states[dst] = RegState::Borrowed;
                }
                ParamCopy::Other => {
                    regs[dst] = regs[r].clone();
                    states[dst] = RegState::Value;
                }
            }
        }
    }

    #[inline]
    fn fast_option_value(
        &self,
        result_ty: u32,
        shape: CaseShape,
        found: Option<Value>,
    ) -> Result<Value, mo_heap::HeapError> {
        let Some(v) = found else {
            return Ok(Value::inline_choice(0, InlinePayload::Empty));
        };
        match shape {
            CaseShape::Empty => Ok(Value::inline_choice(1, InlinePayload::Empty)),
            CaseShape::Inline => match v {
                Value::Int(n) => Ok(Value::inline_choice(1, InlinePayload::Int(n))),
                Value::Bool(b) => Ok(Value::inline_choice(1, InlinePayload::Bool(b))),
                Value::Byte(b) => Ok(Value::inline_choice(1, InlinePayload::Byte(b))),
                Value::Float(x) => Ok(Value::inline_choice(1, InlinePayload::Float(x))),
                Value::Char(c) => Ok(Value::inline_choice(1, InlinePayload::Char(c))),
                other => self
                    .heap
                    .make_option(&self.file.types, result_ty, Some(other)),
            },
            CaseShape::Ref => match v {
                Value::Ref(r) => Ok(Value::ChoiceRef { tag: 1, payload: r }),
                other => self
                    .heap
                    .make_option(&self.file.types, result_ty, Some(other)),
            },
            CaseShape::Boxed => self.heap.make_option(&self.file.types, result_ty, Some(v)),
        }
    }

    #[inline(never)]
    fn exec_fast_text_words(&mut self, base: usize, dst: u16, text: u16) -> Result<(), ()> {
        let s = self.stack.regs[base + usize::from(text)].as_text();
        let out = mo_prim::text_words_value(self.heap, s).map_err(|_| ())?;
        let d = base + usize::from(dst);
        self.stack.regs[d] = out;
        self.stack.states[d] = RegState::Owned;
        Ok(())
    }

    #[inline(never)]
    fn exec_fast_text_trim(
        &mut self,
        base: usize,
        dst: u16,
        text: u16,
        mode: u8,
    ) -> Result<(), ()> {
        let ti = base + usize::from(text);
        let mut tval = std::mem::replace(&mut self.stack.regs[ti], Value::Unit);
        let (start, end) =
            mo_prim::ascii_trim_range(tval.as_text().as_bytes(), mode != 2, mode != 1);
        match self.heap.text_slice(&mut tval, start, end - start) {
            Ok(out) => {
                self.stack.states[ti] = RegState::Moved;
                let d = base + usize::from(dst);
                self.stack.regs[d] = out;
                self.stack.states[d] = RegState::Owned;
                Ok(())
            }
            Err(_) => {
                self.stack.regs[ti] = tval;
                Err(())
            }
        }
    }

    #[inline(never)]
    fn exec_fast_text_ascii_case(
        &mut self,
        base: usize,
        dst: u16,
        text: u16,
        upper: bool,
    ) -> Result<(), ()> {
        let ti = base + usize::from(text);
        let mut tval = std::mem::replace(&mut self.stack.regs[ti], Value::Unit);
        match self.heap.text_ascii_case(&mut tval, upper) {
            Ok(out) => {
                self.stack.states[ti] = RegState::Moved;
                let d = base + usize::from(dst);
                self.stack.regs[d] = out;
                self.stack.states[d] = RegState::Owned;
                Ok(())
            }
            Err(_) => {
                self.stack.regs[ti] = tval;
                Err(())
            }
        }
    }

    #[inline(never)]
    fn exec_fast_text_replace_byte(
        &mut self,
        base: usize,
        dst: u16,
        text: u16,
        pb: u8,
        rb: u8,
    ) -> Result<(), ()> {
        let ti = base + usize::from(text);
        let mut tval = std::mem::replace(&mut self.stack.regs[ti], Value::Unit);
        match self.heap.text_replace_ascii_byte(&mut tval, pb, rb) {
            Ok(out) => {
                self.stack.states[ti] = RegState::Moved;
                let d = base + usize::from(dst);
                self.stack.regs[d] = out;
                self.stack.states[d] = RegState::Owned;
                Ok(())
            }
            Err(_) => {
                self.stack.regs[ti] = tval;
                Err(())
            }
        }
    }

    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "outlined map update fast path takes frame base, registers, callee metadata, and step budget"
    )]
    fn exec_fast_map_update_leaf(
        &mut self,
        base: usize,
        dst: u16,
        arg_start: u32,
        new_frame_bytes: usize,
        mu: crate::decode::MapUpdateLeaf,
        program: &DecodedFunction,
        remaining: u64,
    ) -> Option<u64> {
        let arg_s = arg_start as usize;
        let fn_idx = base + program.extra[arg_s + 3] as usize;
        let closure_fn = match self.stack.regs[fn_idx].as_heap_ref().obj() {
            HeapObj::Closure { function, .. } => *function,
            _ => unreachable!("map update closure arg"),
        };
        let closure_prog = self.decoded.get(self.file, closure_fn as usize);
        let (leaf_op, closure_cost) = closure_prog.leaf_int_op?;
        if remaining < u64::from(mu.some_base_steps) + u64::from(closure_cost)
            || self
                .stack_bytes
                .saturating_add(new_frame_bytes)
                .saturating_add(closure_prog.frame_bytes)
                > self.limits.stack_size
        {
            return None;
        }
        let map_idx = base + program.extra[arg_s] as usize;
        let key = self.stack.regs[base + program.extra[arg_s + 1] as usize].as_int();
        let default = self.stack.regs[base + program.extra[arg_s + 2] as usize].as_int();
        let apply = |n: i64| match leaf_op {
            LeafIntOp::Add(k) => n.checked_add(k),
            LeafIntOp::Sub(k) => n.checked_sub(k),
            LeafIntOp::Mul(k) => n.checked_mul(k),
        };
        let hit = match self.heap.map_update_int_unique(
            &mut self.stack.regs[map_idx],
            key,
            default,
            apply,
        ) {
            Some(Ok(hit)) => hit,
            _ => return None,
        };
        let cost = u64::from(if hit {
            mu.some_base_steps
        } else {
            mu.none_base_steps
        }) + u64::from(closure_cost);
        let map_val = std::mem::replace(&mut self.stack.regs[map_idx], Value::Unit);
        self.stack.states[map_idx] = RegState::Moved;
        self.stack.regs[fn_idx] = Value::Unit;
        self.stack.states[fn_idx] = RegState::Moved;
        let d = base + usize::from(dst);
        self.stack.regs[d] = map_val;
        self.stack.states[d] = RegState::Owned;
        Some(cost)
    }

    #[inline(always)]
    fn exec_fast_list_append(
        &mut self,
        base: usize,
        dst: u16,
        list: u16,
        elem: u16,
        elem_ref: bool,
    ) -> Result<(), ()> {
        let li = base + usize::from(list);
        let ei = base + usize::from(elem);
        let mut list_val = std::mem::replace(&mut self.stack.regs[li], Value::Unit);
        let res = if elem_ref {
            let mut elem_val = std::mem::replace(&mut self.stack.regs[ei], Value::Unit);
            match self.heap.list_append(&mut list_val, &mut elem_val) {
                Ok(out) => {
                    self.stack.states[ei] = RegState::Moved;
                    Ok(out)
                }
                Err(_) => {
                    self.stack.regs[ei] = elem_val;
                    Err(())
                }
            }
        } else {
            let ev = match self.stack.regs[ei] {
                Value::Int(n) => Value::Int(n),
                Value::Bool(b) => Value::Bool(b),
                _ => self.stack.regs[ei].clone(),
            };
            self.heap
                .list_append_copy(&mut list_val, ev)
                .map_err(|_| ())
        };
        match res {
            Ok(out) => {
                self.stack.states[li] = RegState::Moved;
                let d = base + usize::from(dst);
                self.stack.regs[d] = out;
                self.stack.states[d] = RegState::Owned;
                Ok(())
            }
            Err(()) => {
                self.stack.regs[li] = list_val;
                Err(())
            }
        }
    }

    #[inline(always)]
    #[expect(
        clippy::too_many_arguments,
        reason = "fast map set helper takes frame base, register indices, and key/value reference flags"
    )]
    fn exec_fast_map_set(
        &mut self,
        base: usize,
        dst: u16,
        map: u16,
        key: u16,
        val: u16,
        key_ref: bool,
        val_ref: bool,
    ) -> Result<(), ()> {
        let mi = base + usize::from(map);
        let ki = base + usize::from(key);
        let vi = base + usize::from(val);
        let mut map_val = std::mem::replace(&mut self.stack.regs[mi], Value::Unit);
        let res = if !key_ref && !val_ref {
            let kv = match self.stack.regs[ki] {
                Value::Int(n) => Value::Int(n),
                Value::Bool(b) => Value::Bool(b),
                _ => self.stack.regs[ki].clone(),
            };
            let vv = match self.stack.regs[vi] {
                Value::Int(n) => Value::Int(n),
                Value::Bool(b) => Value::Bool(b),
                _ => self.stack.regs[vi].clone(),
            };
            self.heap
                .map_set_copy(&self.file.types, &mut map_val, kv, vv)
                .map_err(|_| ())
        } else {
            let mut key_val = if key_ref {
                std::mem::replace(&mut self.stack.regs[ki], Value::Unit)
            } else {
                self.stack.regs[ki].clone()
            };
            let mut val_val = if val_ref {
                std::mem::replace(&mut self.stack.regs[vi], Value::Unit)
            } else {
                self.stack.regs[vi].clone()
            };
            match self
                .heap
                .map_set(&self.file.types, &mut map_val, &mut key_val, &mut val_val)
            {
                Ok(out) => {
                    if key_ref {
                        self.stack.states[ki] = RegState::Moved;
                    }
                    if val_ref {
                        self.stack.states[vi] = RegState::Moved;
                    }
                    Ok(out)
                }
                Err(_) => {
                    if key_ref {
                        self.stack.regs[ki] = key_val;
                    }
                    if val_ref {
                        self.stack.regs[vi] = val_val;
                    }
                    Err(())
                }
            }
        };
        match res {
            Ok(out) => {
                self.stack.states[mi] = RegState::Moved;
                let d = base + usize::from(dst);
                self.stack.regs[d] = out;
                self.stack.states[d] = RegState::Owned;
                Ok(())
            }
            Err(()) => {
                self.stack.regs[mi] = map_val;
                Err(())
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn fast_stop_overflow(
        &mut self,
        start_steps: u64,
        steps: u64,
        pc: u32,
        top_end: usize,
    ) -> StepOutcome {
        self.sync_fast_state(start_steps, steps, pc, top_end);
        self.stop("overflow: Int", None, 0, None)
    }

    #[cold]
    #[inline(never)]
    fn fast_stop_div_zero(
        &mut self,
        start_steps: u64,
        steps: u64,
        pc: u32,
        top_end: usize,
    ) -> StepOutcome {
        self.sync_fast_state(start_steps, steps, pc, top_end);
        self.stop("dividing by zero", None, 0, None)
    }

    #[cold]
    #[inline(never)]
    fn fast_stop_oom(
        &mut self,
        start_steps: u64,
        steps: u64,
        pc: u32,
        top_end: usize,
    ) -> StepOutcome {
        self.sync_fast_state(start_steps, steps, pc, top_end);
        self.oom()
    }

    #[cold]
    #[inline(never)]
    fn fast_stop_depth(
        &mut self,
        start_steps: u64,
        steps: u64,
        pc: u32,
        top_end: usize,
    ) -> StepOutcome {
        self.sync_fast_state(start_steps, steps, pc, top_end);
        self.stop(
            "out of stack",
            Some("--max-depth"),
            self.limits.call_depth as usize,
            None,
        )
    }

    #[cold]
    #[inline(never)]
    fn fast_stop_stack(
        &mut self,
        start_steps: u64,
        steps: u64,
        pc: u32,
        top_end: usize,
    ) -> StepOutcome {
        self.sync_fast_state(start_steps, steps, pc, top_end);
        self.stop(
            "out of stack",
            Some("--max-stack"),
            self.limits.stack_size,
            None,
        )
    }

    #[cfg(feature = "jit")]
    pub(crate) fn jit_fast_primitive(&mut self, pc: u32) -> Option<Option<StepOutcome>> {
        let frame = self.cur_frame();
        let base = frame.base;
        let end = base + frame.reg_count;
        let program = self.decoded.get(self.file, frame.function as usize);
        let ip = program.by_pc[pc as usize] as usize;
        let steps = self.steps_done;
        let result = match program.fast[ip] {
            FastOp::PrimListAppend {
                dst,
                list,
                elem,
                elem_ref,
            } => self.exec_fast_list_append(base, dst, list, elem, elem_ref),
            FastOp::PrimMapSet {
                dst,
                map,
                key,
                val,
                key_ref,
                val_ref,
            } => self.exec_fast_map_set(base, dst, map, key, val, key_ref, val_ref),
            _ => return None,
        };
        if result.is_err() {
            return Some(Some(self.fast_stop_oom(steps, steps + 1, pc, end)));
        }
        self.sync_fast_state(steps, steps + 1, program.pcs[ip + 1], end);
        Some(None)
    }

    pub(crate) fn run_loop_fast(&mut self) -> StepOutcome {
        let mut jit_handoff = false;
        self.run_fast_inner::<false>(&mut jit_handoff)
    }

    #[cfg(feature = "jit")]
    pub(crate) fn run_fast_for_jit(&mut self) -> Option<StepOutcome> {
        let mut jit_handoff = false;
        let out = self.run_fast_inner::<true>(&mut jit_handoff);
        if jit_handoff { None } else { Some(out) }
    }

    fn run_fast_inner<const WITH_JIT: bool>(&mut self, jit_handoff: &mut bool) -> StepOutcome {
        let mut start_steps = self.steps_done;
        let mut steps = start_steps;
        let mut remaining = self.fast_slice_budget();
        let mut keep_running_capped = false;
        #[cfg(feature = "jit")]
        if WITH_JIT && self.keep_running.is_some() && remaining > MO_LIMIT_PROCESS_REDUCTIONS {
            remaining = MO_LIMIT_PROCESS_REDUCTIONS;
            keep_running_capped = true;
        }
        let mut fn_cache: [(u32, Option<&DecodedFunction>); 4] = [(u32::MAX, None); 4];

        let (mut program, mut base, mut top_end, mut ip): (&DecodedFunction, usize, usize, usize) = {
            let f = self.cur_frame();
            let prog = self.decoded.get(self.file, f.function as usize);
            fn_cache[(f.function as usize) & 3] = (f.function, Some(prog));
            let ip = prog.by_pc[f.pc as usize] as usize;
            (prog, f.base, f.base + f.reg_count, ip)
        };

        macro_rules! jump_to {
            ($target:expr) => {{
                let next_ip: usize = $target;
                #[cfg(feature = "jit")]
                if WITH_JIT && next_ip <= ip {
                    let cur_fn = self.cur_frame().function;
                    if self.native.is_some_and(|jit| jit.record_backedge(cur_fn)) {
                        self.sync_fast_state(start_steps, steps, program.pcs[next_ip], top_end);
                        *jit_handoff = true;
                        return StepOutcome::Yielded;
                    }
                }
                ip = next_ip;
            }};
        }

        macro_rules! lookup_fn {
            ($fn_id:expr) => {{
                let id: u32 = $fn_id;
                let slot = (id as usize) & 3;
                if fn_cache[slot].0 == id
                    && let Some(cached) = fn_cache[slot].1
                {
                    cached
                } else {
                    let loaded = self.decoded.get(self.file, id as usize);
                    fn_cache[slot] = (id, Some(loaded));
                    loaded
                }
            }};
        }

        macro_rules! fallback_one {
            () => {{
                self.sync_fast_state(start_steps, steps, program.pcs[ip], top_end);
                if let Some(out) = self.step_one_slow() {
                    return out;
                }
                #[cfg(feature = "jit")]
                if WITH_JIT {
                    let f = self.cur_frame();
                    if self.native.is_some_and(|jit| {
                        jit.can_enter(f.function) || (f.pc == 0 && jit.record_call(f.function))
                    }) {
                        *jit_handoff = true;
                        return StepOutcome::Yielded;
                    }
                }
                start_steps = self.steps_done;
                steps = start_steps;
                remaining = self.fast_slice_budget();
                keep_running_capped = false;
                #[cfg(feature = "jit")]
                if WITH_JIT
                    && self.keep_running.is_some()
                    && remaining > MO_LIMIT_PROCESS_REDUCTIONS
                {
                    remaining = MO_LIMIT_PROCESS_REDUCTIONS;
                    keep_running_capped = true;
                }
                let f = self.cur_frame();
                base = f.base;
                top_end = f.base + f.reg_count;
                program = lookup_fn!(f.function);
                ip = program.by_pc[f.pc as usize] as usize;
                continue;
            }};
        }

        loop {
            if remaining == 0 {
                self.sync_fast_state(start_steps, steps, program.pcs[ip], top_end);
                if WITH_JIT && keep_running_capped {
                    *jit_handoff = true;
                    return StepOutcome::Yielded;
                }
                if self.work_remaining == Some(0) {
                    return StepOutcome::Done(ControlledOutcome::Cancelled);
                }
                return StepOutcome::Yielded;
            }

            let op = program.fast[ip];
            match op {
                FastOp::AddInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    let Some(v) = x.checked_add(y) else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::SubInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    let Some(v) = x.checked_sub(y) else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::MulInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    let Some(v) = x.checked_mul(y) else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::DivInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    if y == 0 {
                        return self.fast_stop_div_zero(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    }
                    let Some(v) = x.checked_div(y) else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::RemInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    if y == 0 {
                        return self.fast_stop_div_zero(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    }
                    let v = if x == i64::MIN && y == -1 { 0 } else { x % y };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::NegInt { dst, src } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(src)].as_int();
                    let Some(v) = x.checked_neg() else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps,
                            program.pcs[ip],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::EqInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    let d = base + usize::from(dst);
                    regs[d] = Value::Bool(x == y);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::LtInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    let d = base + usize::from(dst);
                    regs[d] = Value::Bool(x < y);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::LeInt { dst, a, b } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let x = regs[base + usize::from(a)].as_int();
                    let y = regs[base + usize::from(b)].as_int();
                    let d = base + usize::from(dst);
                    regs[d] = Value::Bool(x <= y);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::CompareBranch {
                    cmp,
                    dst,
                    a,
                    b,
                    t_ip,
                    f_ip,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let regs = &mut self.stack.regs;
                    let lhs = regs[base + usize::from(a)].as_int();
                    let rhs = regs[base + usize::from(b)].as_int();
                    let flag = match cmp {
                        CmpOp::Lt => lhs < rhs,
                        CmpOp::Le => lhs <= rhs,
                        CmpOp::Eq => lhs == rhs,
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Bool(flag);
                    self.stack.states[d] = RegState::Value;
                    jump_to!(if flag { t_ip as usize } else { f_ip as usize });
                }
                FastOp::ConstAddInt {
                    c_dst,
                    dst,
                    lhs,
                    imm,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    let cd = base + usize::from(c_dst);
                    regs[cd] = Value::Int(imm);
                    states[cd] = RegState::Value;
                    let x = regs[base + usize::from(lhs)].as_int();
                    let Some(v) = x.checked_add(imm) else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps,
                            program.pcs[ip + 1],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    states[d] = RegState::Value;
                    ip += 2;
                }
                FastOp::ConstRemInt {
                    c_dst,
                    dst,
                    lhs,
                    imm,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    let cd = base + usize::from(c_dst);
                    regs[cd] = Value::Int(imm);
                    states[cd] = RegState::Value;
                    let x = regs[base + usize::from(lhs)].as_int();
                    let v = if x == i64::MIN && imm == -1 {
                        0
                    } else {
                        x % imm
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(v);
                    states[d] = RegState::Value;
                    ip += 2;
                }
                FastOp::AddConst {
                    dst,
                    a,
                    b,
                    c_dst,
                    imm,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    let lhs = regs[base + usize::from(a)].as_int();
                    let rhs = regs[base + usize::from(b)].as_int();
                    let Some(sum) = lhs.checked_add(rhs) else {
                        return self.fast_stop_overflow(
                            start_steps,
                            steps - 1,
                            program.pcs[ip],
                            top_end,
                        );
                    };
                    let d = base + usize::from(dst);
                    regs[d] = Value::Int(sum);
                    states[d] = RegState::Value;
                    let cd = base + usize::from(c_dst);
                    regs[cd] = Value::Int(imm);
                    states[cd] = RegState::Value;
                    ip += 2;
                }
                FastOp::MoveInt { dst, src } => {
                    remaining -= 1;
                    steps += 1;
                    Self::fast_move_int(
                        &mut self.stack.regs,
                        &mut self.stack.states,
                        base,
                        dst,
                        src,
                    );
                    ip += 1;
                }
                FastOp::MoveVal { dst, src } => {
                    remaining -= 1;
                    steps += 1;
                    Self::fast_move_val(
                        &mut self.stack.regs,
                        &mut self.stack.states,
                        base,
                        dst,
                        src,
                    );
                    ip += 1;
                }
                FastOp::MoveRef { dst, src } => {
                    remaining -= 1;
                    steps += 1;
                    Self::fast_move_ref(
                        &mut self.stack.regs,
                        &mut self.stack.states,
                        base,
                        dst,
                        src,
                    );
                    ip += 1;
                }
                FastOp::MovePair {
                    d0,
                    s0,
                    d1,
                    s1,
                    flags,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        d0,
                        s0,
                        MoveKind::from_bits(flags & 3),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        d1,
                        s1,
                        MoveKind::from_bits((flags >> 2) & 3),
                    );
                    ip += 2;
                }
                FastOp::MovePairJump {
                    d0,
                    s0,
                    d1,
                    s1,
                    flags,
                    target_ip,
                } => {
                    if remaining < 3 {
                        fallback_one!();
                    }
                    remaining -= 3;
                    steps += 3;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        d0,
                        s0,
                        MoveKind::from_bits(flags & 3),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        d1,
                        s1,
                        MoveKind::from_bits((flags >> 2) & 3),
                    );
                    jump_to!(target_ip as usize);
                }
                FastOp::MoveQuadJump {
                    extra_idx,
                    target_ip,
                } => {
                    if remaining < 5 {
                        fallback_one!();
                    }
                    remaining -= 5;
                    steps += 5;
                    let ei = extra_idx as usize;
                    let w0 = program.extra[ei];
                    let w1 = program.extra[ei + 1];
                    let w2 = program.extra[ei + 2];
                    let w3 = program.extra[ei + 3];
                    let flags = program.extra[ei + 4];
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w0 as u16,
                        (w0 >> 16) as u16,
                        MoveKind::from_bits((flags & 3) as u8),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w1 as u16,
                        (w1 >> 16) as u16,
                        MoveKind::from_bits(((flags >> 2) & 3) as u8),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w2 as u16,
                        (w2 >> 16) as u16,
                        MoveKind::from_bits(((flags >> 8) & 3) as u8),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w3 as u16,
                        (w3 >> 16) as u16,
                        MoveKind::from_bits(((flags >> 10) & 3) as u8),
                    );
                    jump_to!(target_ip as usize);
                }
                FastOp::LoopStepJump {
                    extra_idx,
                    steps: op_steps,
                    target_ip,
                } => {
                    let k = u64::from(op_steps);
                    if remaining < k {
                        fallback_one!();
                    }
                    remaining -= k;
                    steps += k;
                    let ei = extra_idx as usize;
                    let w0 = program.extra[ei];
                    let w1 = program.extra[ei + 1];
                    let w2 = program.extra[ei + 2];
                    let w3 = program.extra[ei + 3];
                    let flags = program.extra[ei + 4];
                    let c0_s = program.extra[ei + 5] as usize;
                    let c0_e = c0_s + program.extra[ei + 6] as usize;
                    let c1_s = program.extra[ei + 7] as usize;
                    let c1_e = c1_s + program.extra[ei + 8] as usize;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w0 as u16,
                        (w0 >> 16) as u16,
                        MoveKind::from_bits((flags & 3) as u8),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w1 as u16,
                        (w1 >> 16) as u16,
                        MoveKind::from_bits(((flags >> 2) & 3) as u8),
                    );
                    for &reg in &program.extra[c0_s..c0_e] {
                        let idx = base + reg as usize;
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                        states[idx] = RegState::Undefined;
                    }
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w2 as u16,
                        (w2 >> 16) as u16,
                        MoveKind::from_bits(((flags >> 8) & 3) as u8),
                    );
                    Self::fast_move_kind(
                        regs,
                        states,
                        base,
                        w3 as u16,
                        (w3 >> 16) as u16,
                        MoveKind::from_bits(((flags >> 10) & 3) as u8),
                    );
                    for &reg in &program.extra[c1_s..c1_e] {
                        let idx = base + reg as usize;
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                        states[idx] = RegState::Undefined;
                    }
                    jump_to!(target_ip as usize);
                }
                FastOp::InitRunJump {
                    start,
                    count,
                    target_ip,
                } => {
                    let k = u64::from(count) + 1;
                    if remaining < k {
                        fallback_one!();
                    }
                    remaining -= k;
                    steps += k;
                    let s = start as usize;
                    let e = s + usize::from(count);
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    for &word in &program.extra[s..e] {
                        let d = base + (word & 0xffff) as usize;
                        regs[d] = match word >> 16 {
                            0 => Value::Int(0),
                            1 => Value::inline_choice(0, InlinePayload::Empty),
                            2 => Value::Bool(false),
                            _ => Value::Bool(true),
                        };
                        states[d] = RegState::Value;
                    }
                    jump_to!(target_ip as usize);
                }
                FastOp::Clear { reg } => {
                    remaining -= 1;
                    steps += 1;
                    let idx = base + usize::from(reg);
                    if !matches!(self.stack.regs[idx], Value::Unit) {
                        self.stack.regs[idx] = Value::Unit;
                    }
                    self.stack.states[idx] = RegState::Undefined;
                    ip += 1;
                }
                FastOp::ClearRun {
                    start,
                    count,
                    unique,
                } => {
                    let k = u64::from(count);
                    if remaining < k {
                        fallback_one!();
                    }
                    remaining -= k;
                    steps += k;
                    let s = start as usize;
                    let e = s + usize::from(unique);
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    for &reg in &program.extra[s..e] {
                        let idx = base + reg as usize;
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                        states[idx] = RegState::Undefined;
                    }
                    ip += usize::from(count);
                }
                FastOp::ClearRunJump {
                    start,
                    count,
                    unique,
                    target_ip,
                } => {
                    let k = u64::from(count) + 1;
                    if remaining < k {
                        fallback_one!();
                    }
                    remaining -= k;
                    steps += k;
                    let s = start as usize;
                    let e = s + usize::from(unique);
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    for &reg in &program.extra[s..e] {
                        let idx = base + reg as usize;
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                        states[idx] = RegState::Undefined;
                    }
                    jump_to!(target_ip as usize);
                }
                FastOp::Dup { dst, src, dst_ref } => {
                    remaining -= 1;
                    steps += 1;
                    let d = base + usize::from(dst);
                    let s = base + usize::from(src);
                    self.stack.regs[d] = self.stack.regs[s].clone();
                    self.stack.states[d] = if dst_ref {
                        RegState::Owned
                    } else {
                        RegState::Value
                    };
                    ip += 1;
                }
                FastOp::DropReg { reg, is_ref } => {
                    remaining -= 1;
                    steps += 1;
                    if is_ref {
                        let idx = base + usize::from(reg);
                        self.stack.states[idx] = RegState::Moved;
                        let dropped = std::mem::replace(&mut self.stack.regs[idx], Value::Unit);
                        drop(dropped);
                    }
                    ip += 1;
                }
                FastOp::ConstInt { dst, val } => {
                    remaining -= 1;
                    steps += 1;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = Value::Int(val);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::ConstBool { dst, val } => {
                    remaining -= 1;
                    steps += 1;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = Value::Bool(val);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::ConstOther { dst, k, dst_ref } => {
                    remaining -= 1;
                    steps += 1;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = self.constants[k as usize].clone();
                    self.stack.states[d] = if dst_ref {
                        RegState::Borrowed
                    } else {
                        RegState::Value
                    };
                    ip += 1;
                }
                FastOp::ConstDup {
                    dst0,
                    dst1,
                    k,
                    dst_ref,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let val = self.constants[k as usize].clone();
                    let d0 = base + usize::from(dst0);
                    let d1 = base + usize::from(dst1);
                    self.stack.regs[d0] = val.clone();
                    self.stack.regs[d1] = val;
                    if dst_ref {
                        self.stack.states[d0] = RegState::Borrowed;
                        self.stack.states[d1] = RegState::Owned;
                    } else {
                        self.stack.states[d0] = RegState::Value;
                        self.stack.states[d1] = RegState::Value;
                    }
                    ip += 2;
                }
                FastOp::MakeCaseEmpty { dst, tag } => {
                    remaining -= 1;
                    steps += 1;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = Value::inline_choice(u32::from(tag), InlinePayload::Empty);
                    self.stack.states[d] = if program.is_ref[usize::from(dst)] {
                        RegState::Owned
                    } else {
                        RegState::Value
                    };
                    ip += 1;
                }
                FastOp::Jump { target_ip } => {
                    remaining -= 1;
                    steps += 1;
                    jump_to!(target_ip as usize);
                }
                FastOp::Branch { cond, t_ip, f_ip } => {
                    remaining -= 1;
                    steps += 1;
                    let flag = self.stack.regs[base + usize::from(cond)].as_bool();
                    jump_to!(if flag { t_ip as usize } else { f_ip as usize });
                }
                FastOp::Switch {
                    scrut,
                    start,
                    count,
                } => {
                    remaining -= 1;
                    steps += 1;
                    let tag = self.stack.regs[base + usize::from(scrut)].as_tag() as usize;
                    debug_assert!(tag < usize::from(count));
                    jump_to!(program.extra[start as usize + tag] as usize);
                }
                FastOp::CaseFieldInline { dst, src, kind } => {
                    remaining -= 1;
                    steps += 1;
                    let s = base + usize::from(src);
                    let val = match &self.stack.regs[s] {
                        Value::ChoiceInline { tag, bits } => {
                            inline_payload_to_value(tag.payload(*bits), kind)
                        }
                        _ => unreachable!("expected ChoiceInline"),
                    };
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = val;
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::CaseFieldRef { dst, src } => {
                    remaining -= 1;
                    steps += 1;
                    let s = base + usize::from(src);
                    let val = match &self.stack.regs[s] {
                        Value::ChoiceRef { payload, .. } => Value::Ref(payload.clone()),
                        _ => unreachable!("expected ChoiceRef"),
                    };
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = val;
                    self.stack.states[d] = RegState::Owned;
                    ip += 1;
                }
                FastOp::CaseFieldBoxed {
                    dst,
                    src,
                    field,
                    dst_ref,
                } => {
                    remaining -= 1;
                    steps += 1;
                    let s = base + usize::from(src);
                    let val = match &self.stack.regs[s] {
                        Value::ChoiceRef { payload, .. } => match payload.obj() {
                            HeapObj::CaseBlock { fields, .. } => fields[usize::from(field)].clone(),
                            _ => unreachable!("expected CaseBlock payload"),
                        },
                        _ => unreachable!("expected ChoiceRef"),
                    };
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = val;
                    self.stack.states[d] = if dst_ref {
                        RegState::Owned
                    } else {
                        RegState::Value
                    };
                    ip += 1;
                }
                FastOp::CallDirect {
                    dst,
                    callee,
                    arg_start,
                    arg_count,
                } => {
                    let callee_prog = lookup_fn!(callee);
                    let new_depth = self.stack.frames.len() + 1;
                    if (new_depth as u32) > self.limits.call_depth {
                        return self.fast_stop_depth(
                            start_steps,
                            steps + 1,
                            program.pcs[ip],
                            top_end,
                        );
                    }
                    let new_frame_bytes = callee_prog.frame_bytes;
                    if self.stack_bytes.saturating_add(new_frame_bytes) > self.limits.stack_size {
                        return self.fast_stop_stack(
                            start_steps,
                            steps + 1,
                            program.pcs[ip],
                            top_end,
                        );
                    }
                    if let Some(mu) = callee_prog.map_update_leaf
                        && (new_depth + 1) as u32 <= self.limits.call_depth
                        && let Some(cost) = self.exec_fast_map_update_leaf(
                            base,
                            dst,
                            arg_start,
                            new_frame_bytes,
                            mu,
                            program,
                            remaining,
                        )
                    {
                        remaining -= cost;
                        steps += cost;
                        ip += 1;
                        continue;
                    }
                    if let Some((leaf_op, 4)) = callee_prog.leaf_int_op
                        && remaining >= 4
                    {
                        let arg_reg = program.extra[arg_start as usize] as usize;
                        let x = self.stack.regs[base + arg_reg].as_int();
                        let res = match leaf_op {
                            LeafIntOp::Add(k) => x.checked_add(k),
                            LeafIntOp::Sub(k) => x.checked_sub(k),
                            LeafIntOp::Mul(k) => x.checked_mul(k),
                        };
                        if let Some(v) = res {
                            remaining -= 4;
                            steps += 4;
                            let d = base + usize::from(dst);
                            self.stack.regs[d] = Value::Int(v);
                            self.stack.states[d] = RegState::Value;
                            ip += 1;
                            continue;
                        }
                    }
                    remaining -= 1;
                    steps += 1;
                    self.cur_frame_mut().pc = program.pcs[ip];
                    let new_base = top_end;
                    let callee_regs = callee_prog.reg_count;
                    let new_end = new_base + callee_regs;
                    let old_len = self.stack.states.len();
                    if new_end > old_len {
                        self.stack.regs.resize_with(new_end, || Value::Unit);
                        self.stack.states.resize(new_end, RegState::Undefined);
                    }
                    let clear_from = new_base + usize::from(arg_count);
                    let clear_to = old_len.min(new_end);
                    if clear_from < clear_to {
                        self.stack.states[clear_from..clear_to].fill(RegState::Undefined);
                    }
                    let arg_s = arg_start as usize;
                    let arg_e = arg_s + usize::from(arg_count);
                    Self::fast_copy_params(
                        &mut self.stack.regs,
                        &mut self.stack.states,
                        base,
                        new_base,
                        &program.extra[arg_s..arg_e],
                        &callee_prog.param_copy,
                    );
                    *self.stack_bytes += new_frame_bytes;
                    self.stack.frames.push(Frame {
                        function: callee,
                        pc: 0,
                        destination: u32::from(dst),
                        resume_pc: program.pcs[ip + 1],
                        resume_ip: (ip + 1) as u32,
                        frame_bytes: new_frame_bytes,
                        base: new_base,
                        reg_count: callee_regs,
                    });
                    base = new_base;
                    top_end = new_end;
                    ip = 0;
                    program = callee_prog;
                    #[cfg(feature = "jit")]
                    if WITH_JIT && self.native.is_some_and(|jit| jit.record_call(callee)) {
                        self.sync_fast_state(start_steps, steps, 0, top_end);
                        *jit_handoff = true;
                        return StepOutcome::Yielded;
                    }
                }
                FastOp::CallClosure {
                    dst,
                    target,
                    arg_start,
                    arg_count,
                } => {
                    let target_idx = base + usize::from(target);
                    let callee = match self.stack.regs[target_idx].as_heap_ref().obj() {
                        HeapObj::Closure { function, .. } => *function,
                        _ => unreachable!("CALL_CLOSURE on non-closure"),
                    };
                    let callee_prog = lookup_fn!(callee);
                    let new_depth = self.stack.frames.len() + 1;
                    if (new_depth as u32) > self.limits.call_depth {
                        return self.fast_stop_depth(
                            start_steps,
                            steps + 1,
                            program.pcs[ip],
                            top_end,
                        );
                    }
                    let new_frame_bytes = callee_prog.frame_bytes;
                    if self.stack_bytes.saturating_add(new_frame_bytes) > self.limits.stack_size {
                        return self.fast_stop_stack(
                            start_steps,
                            steps + 1,
                            program.pcs[ip],
                            top_end,
                        );
                    }
                    if let Some((leaf_op, cost)) = callee_prog.leaf_int_op
                        && remaining >= u64::from(cost)
                    {
                        let arg_reg = program.extra[arg_start as usize] as usize;
                        let x = self.stack.regs[base + arg_reg].as_int();
                        let res = match leaf_op {
                            LeafIntOp::Add(k) => x.checked_add(k),
                            LeafIntOp::Sub(k) => x.checked_sub(k),
                            LeafIntOp::Mul(k) => x.checked_mul(k),
                        };
                        if let Some(v) = res {
                            remaining -= u64::from(cost);
                            steps += u64::from(cost);
                            self.stack.regs[target_idx] = Value::Unit;
                            self.stack.states[target_idx] = RegState::Moved;
                            let d = base + usize::from(dst);
                            self.stack.regs[d] = Value::Int(v);
                            self.stack.states[d] = RegState::Value;
                            ip += 1;
                            continue;
                        }
                    }
                    remaining -= 1;
                    steps += 1;
                    self.cur_frame_mut().pc = program.pcs[ip];
                    let new_base = top_end;
                    let callee_regs = callee_prog.reg_count;
                    let new_end = new_base + callee_regs;
                    let env_slot = usize::from(arg_count);
                    let old_len = self.stack.states.len();
                    if new_end > old_len {
                        self.stack.regs.resize_with(new_end, || Value::Unit);
                        self.stack.states.resize(new_end, RegState::Undefined);
                    }
                    let clear_from = new_base + env_slot + 1;
                    let clear_to = old_len.min(new_end);
                    if clear_from < clear_to {
                        self.stack.states[clear_from..clear_to].fill(RegState::Undefined);
                    }
                    let arg_s = arg_start as usize;
                    let arg_e = arg_s + usize::from(arg_count);
                    Self::fast_copy_params(
                        &mut self.stack.regs,
                        &mut self.stack.states,
                        base,
                        new_base,
                        &program.extra[arg_s..arg_e],
                        &callee_prog.param_copy,
                    );
                    self.stack.regs[new_base + env_slot] =
                        std::mem::replace(&mut self.stack.regs[target_idx], Value::Unit);
                    self.stack.states[target_idx] = RegState::Moved;
                    self.stack.states[new_base + env_slot] = RegState::Owned;
                    *self.stack_bytes += new_frame_bytes;
                    self.stack.frames.push(Frame {
                        function: callee,
                        pc: 0,
                        destination: u32::from(dst),
                        resume_pc: program.pcs[ip + 1],
                        resume_ip: (ip + 1) as u32,
                        frame_bytes: new_frame_bytes,
                        base: new_base,
                        reg_count: callee_regs,
                    });
                    base = new_base;
                    top_end = new_end;
                    ip = 0;
                    program = callee_prog;
                    #[cfg(feature = "jit")]
                    if WITH_JIT && self.native.is_some_and(|jit| jit.record_call(callee)) {
                        self.sync_fast_state(start_steps, steps, 0, top_end);
                        *jit_handoff = true;
                        return StepOutcome::Yielded;
                    }
                }
                FastOp::Ret { reg, copy } => {
                    remaining -= 1;
                    steps += 1;
                    let r = base + usize::from(reg);
                    let ret_val = match copy {
                        ParamCopy::Int => Value::Int(self.stack.regs[r].as_int()),
                        ParamCopy::Bool => Value::Bool(self.stack.regs[r].as_bool()),
                        ParamCopy::OwnedRef => {
                            std::mem::replace(&mut self.stack.regs[r], Value::Unit)
                        }
                        ParamCopy::Other => self.stack.regs[r].clone(),
                        ParamCopy::BorrowedRef => unreachable!("Ret never uses BorrowedRef"),
                    };
                    let regs = &mut self.stack.regs;
                    for &dr in &program.drop_regs {
                        let idx = base + usize::from(dr);
                        if !matches!(regs[idx], Value::Unit) {
                            regs[idx] = Value::Unit;
                        }
                    }
                    let done = self.pop_frame();
                    *self.stack_bytes -= done.frame_bytes;
                    if self.stack.frames.is_empty() {
                        self.stack.regs.clear();
                        self.stack.states.clear();
                        let executed = steps - start_steps;
                        self.steps_done = steps;
                        if let Some(w) = &mut self.work_remaining {
                            *w -= executed;
                        }
                        if let Some(rd) = &mut self.reductions_left {
                            *rd -= executed;
                        }
                        return StepOutcome::Done(ControlledOutcome::Returned(ret_val));
                    }
                    let caller = self.cur_frame();
                    let caller_fn = caller.function;
                    base = caller.base;
                    top_end = caller.base + caller.reg_count;
                    program = lookup_fn!(caller_fn);
                    let dst = done.destination as usize;
                    let d = base + dst;
                    self.stack.regs[d] = ret_val;
                    self.stack.states[d] = if program.is_ref[dst] {
                        RegState::Owned
                    } else {
                        RegState::Value
                    };
                    ip = if done.resume_ip != u32::MAX {
                        done.resume_ip as usize
                    } else {
                        program.by_pc[done.resume_pc as usize] as usize
                    };
                    #[cfg(feature = "jit")]
                    if WITH_JIT && self.native.is_some_and(|jit| jit.can_enter(caller_fn)) {
                        self.sync_fast_state(start_steps, steps, program.pcs[ip], top_end);
                        *jit_handoff = true;
                        return StepOutcome::Yielded;
                    }
                }
                FastOp::PrimListAppend {
                    dst,
                    list,
                    elem,
                    elem_ref,
                } => {
                    remaining -= 1;
                    steps += 1;
                    if self
                        .exec_fast_list_append(base, dst, list, elem, elem_ref)
                        .is_err()
                    {
                        return self.fast_stop_oom(start_steps, steps, program.pcs[ip], top_end);
                    }
                    ip += 1;
                }
                FastOp::PrimListGet {
                    dst,
                    list,
                    idx,
                    result_ty,
                    shape,
                } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let l = regs[base + usize::from(list)].as_list();
                    let i = regs[base + usize::from(idx)].as_int();
                    let found = if i >= 0 && (i as usize) < l.len() {
                        l.get(i as usize).cloned()
                    } else {
                        None
                    };
                    match self.fast_option_value(result_ty, shape, found) {
                        Ok(val) => {
                            let d = base + usize::from(dst);
                            self.stack.regs[d] = val;
                            self.stack.states[d] = if program.is_ref[usize::from(dst)] {
                                RegState::Owned
                            } else {
                                RegState::Value
                            };
                            ip += 1;
                        }
                        Err(_) => {
                            return self.fast_stop_oom(
                                start_steps,
                                steps,
                                program.pcs[ip],
                                top_end,
                            );
                        }
                    }
                }
                FastOp::PrimListGetBranch {
                    dst,
                    list,
                    idx,
                    extra_idx,
                    shape,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let ei = extra_idx as usize;
                    let result_ty = program.extra[ei];
                    let none_ip = program.extra[ei + 1] as usize;
                    let some_ip = program.extra[ei + 2] as usize;
                    let regs = &mut self.stack.regs;
                    let l = regs[base + usize::from(list)].as_list();
                    let i = regs[base + usize::from(idx)].as_int();
                    let found = if i >= 0 && (i as usize) < l.len() {
                        l.get(i as usize).cloned()
                    } else {
                        None
                    };
                    let is_some = found.is_some();
                    match self.fast_option_value(result_ty, shape, found) {
                        Ok(val) => {
                            let d = base + usize::from(dst);
                            self.stack.regs[d] = val;
                            self.stack.states[d] = if program.is_ref[usize::from(dst)] {
                                RegState::Owned
                            } else {
                                RegState::Value
                            };
                            ip = if is_some { some_ip } else { none_ip };
                        }
                        Err(_) => {
                            return self.fast_stop_oom(
                                start_steps,
                                steps - 1,
                                program.pcs[ip],
                                top_end,
                            );
                        }
                    }
                }
                FastOp::PrimListGetUnpack {
                    dst,
                    list,
                    idx,
                    extra_idx,
                    shape,
                } => {
                    if remaining < 3 {
                        fallback_one!();
                    }
                    let ei = extra_idx as usize;
                    let none_ip = program.extra[ei + 1] as usize;
                    let some_ip = program.extra[ei + 2] as usize;
                    let field_dst = program.extra[ei + 3] as usize;
                    let is_ref_field = program.extra[ei + 4] != 0;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    let l = regs[base + usize::from(list)].as_list();
                    let i = regs[base + usize::from(idx)].as_int();
                    let d = base + usize::from(dst);
                    if i >= 0
                        && let Some(item) = l.get(i as usize)
                    {
                        remaining -= 3;
                        steps += 3;
                        let fd = base + field_dst;
                        if is_ref_field {
                            let r = item.as_heap_ref().clone();
                            regs[d] = Value::ChoiceRef {
                                tag: 1,
                                payload: r.clone(),
                            };
                            states[d] = RegState::Owned;
                            regs[fd] = Value::Ref(r);
                            states[fd] = RegState::Owned;
                        } else {
                            let n = item.as_int();
                            regs[d] = Value::inline_choice(1, InlinePayload::Int(n));
                            states[d] = RegState::Value;
                            regs[fd] = Value::Int(n);
                            states[fd] = RegState::Value;
                        }
                        ip = some_ip + 1;
                    } else {
                        remaining -= 2;
                        steps += 2;
                        regs[d] = Value::inline_choice(0, InlinePayload::Empty);
                        states[d] = if shape == CaseShape::Ref {
                            RegState::Owned
                        } else {
                            RegState::Value
                        };
                        ip = none_ip;
                    }
                }
                FastOp::PrimListSize { dst, list } => {
                    remaining -= 1;
                    steps += 1;
                    let len = self.stack.regs[base + usize::from(list)].as_list().len() as i64;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = Value::Int(len);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::PrimMapGet {
                    dst,
                    map,
                    key,
                    result_ty,
                    shape,
                } => {
                    remaining -= 1;
                    steps += 1;
                    let regs = &mut self.stack.regs;
                    let m = regs[base + usize::from(map)].as_map();
                    let k = &regs[base + usize::from(key)];
                    let found = m.get(&self.file.types, self.heap.hash_key(), k).cloned();
                    match self.fast_option_value(result_ty, shape, found) {
                        Ok(val) => {
                            let d = base + usize::from(dst);
                            self.stack.regs[d] = val;
                            self.stack.states[d] = if program.is_ref[usize::from(dst)] {
                                RegState::Owned
                            } else {
                                RegState::Value
                            };
                            ip += 1;
                        }
                        Err(_) => {
                            return self.fast_stop_oom(
                                start_steps,
                                steps,
                                program.pcs[ip],
                                top_end,
                            );
                        }
                    }
                }
                FastOp::PrimMapGetBranch {
                    dst,
                    map,
                    key,
                    extra_idx,
                    shape,
                } => {
                    if remaining < 2 {
                        fallback_one!();
                    }
                    remaining -= 2;
                    steps += 2;
                    let ei = extra_idx as usize;
                    let result_ty = program.extra[ei];
                    let none_ip = program.extra[ei + 1] as usize;
                    let some_ip = program.extra[ei + 2] as usize;
                    let regs = &mut self.stack.regs;
                    let m = regs[base + usize::from(map)].as_map();
                    let k = &regs[base + usize::from(key)];
                    let found = m.get(&self.file.types, self.heap.hash_key(), k).cloned();
                    let is_some = found.is_some();
                    match self.fast_option_value(result_ty, shape, found) {
                        Ok(val) => {
                            let d = base + usize::from(dst);
                            self.stack.regs[d] = val;
                            self.stack.states[d] = if program.is_ref[usize::from(dst)] {
                                RegState::Owned
                            } else {
                                RegState::Value
                            };
                            ip = if is_some { some_ip } else { none_ip };
                        }
                        Err(_) => {
                            return self.fast_stop_oom(
                                start_steps,
                                steps - 1,
                                program.pcs[ip],
                                top_end,
                            );
                        }
                    }
                }
                FastOp::PrimMapGetUnpack {
                    dst,
                    map,
                    key,
                    extra_idx,
                    shape,
                } => {
                    if remaining < 3 {
                        fallback_one!();
                    }
                    let ei = extra_idx as usize;
                    let none_ip = program.extra[ei + 1] as usize;
                    let some_ip = program.extra[ei + 2] as usize;
                    let field_dst = program.extra[ei + 3] as usize;
                    let is_ref_field = program.extra[ei + 4] != 0;
                    let regs = &mut self.stack.regs;
                    let states = &mut self.stack.states;
                    let m = regs[base + usize::from(map)].as_map();
                    let k = &regs[base + usize::from(key)];
                    let found = m.get(&self.file.types, self.heap.hash_key(), k);
                    let d = base + usize::from(dst);
                    if let Some(item) = found {
                        remaining -= 3;
                        steps += 3;
                        let fd = base + field_dst;
                        if is_ref_field {
                            let r = item.as_heap_ref().clone();
                            regs[d] = Value::ChoiceRef {
                                tag: 1,
                                payload: r.clone(),
                            };
                            states[d] = RegState::Owned;
                            regs[fd] = Value::Ref(r);
                            states[fd] = RegState::Owned;
                        } else {
                            let n = item.as_int();
                            regs[d] = Value::inline_choice(1, InlinePayload::Int(n));
                            states[d] = RegState::Value;
                            regs[fd] = Value::Int(n);
                            states[fd] = RegState::Value;
                        }
                        ip = some_ip + 1;
                    } else {
                        remaining -= 2;
                        steps += 2;
                        regs[d] = Value::inline_choice(0, InlinePayload::Empty);
                        states[d] = if shape == CaseShape::Ref {
                            RegState::Owned
                        } else {
                            RegState::Value
                        };
                        ip = none_ip;
                    }
                }
                FastOp::PrimMapSet {
                    dst,
                    map,
                    key,
                    val,
                    key_ref,
                    val_ref,
                } => {
                    remaining -= 1;
                    steps += 1;
                    if self
                        .exec_fast_map_set(base, dst, map, key, val, key_ref, val_ref)
                        .is_err()
                    {
                        return self.fast_stop_oom(start_steps, steps, program.pcs[ip], top_end);
                    }
                    ip += 1;
                }
                FastOp::PrimMapSize { dst, map } => {
                    remaining -= 1;
                    steps += 1;
                    let len = self.stack.regs[base + usize::from(map)].as_map().len() as i64;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = Value::Int(len);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::PrimTextByteCount { dst, text } => {
                    remaining -= 1;
                    steps += 1;
                    let len = self.stack.regs[base + usize::from(text)].as_text().len() as i64;
                    let d = base + usize::from(dst);
                    self.stack.regs[d] = Value::Int(len);
                    self.stack.states[d] = RegState::Value;
                    ip += 1;
                }
                FastOp::PrimTextTrim { dst, text, mode } => {
                    remaining -= 1;
                    steps += 1;
                    if self.exec_fast_text_trim(base, dst, text, mode).is_err() {
                        return self.fast_stop_oom(start_steps, steps, program.pcs[ip], top_end);
                    }
                    ip += 1;
                }
                FastOp::PrimTextAsciiCase { dst, text, upper } => {
                    remaining -= 1;
                    steps += 1;
                    if self
                        .exec_fast_text_ascii_case(base, dst, text, upper)
                        .is_err()
                    {
                        return self.fast_stop_oom(start_steps, steps, program.pcs[ip], top_end);
                    }
                    ip += 1;
                }
                FastOp::PrimTextReplace {
                    dst,
                    text,
                    pat,
                    rep,
                } => {
                    let pat_s = self.stack.regs[base + usize::from(pat)].as_text();
                    let rep_s = self.stack.regs[base + usize::from(rep)].as_text();
                    if pat_s.len() == 1 && rep_s.len() == 1 {
                        remaining -= 1;
                        steps += 1;
                        let pb = pat_s.as_bytes()[0];
                        let rb = rep_s.as_bytes()[0];
                        if self
                            .exec_fast_text_replace_byte(base, dst, text, pb, rb)
                            .is_err()
                        {
                            return self.fast_stop_oom(
                                start_steps,
                                steps,
                                program.pcs[ip],
                                top_end,
                            );
                        }
                        ip += 1;
                    } else {
                        fallback_one!();
                    }
                }
                FastOp::PrimTextWords { dst, text } => {
                    remaining -= 1;
                    steps += 1;
                    if self.exec_fast_text_words(base, dst, text).is_err() {
                        return self.fast_stop_oom(start_steps, steps, program.pcs[ip], top_end);
                    }
                    ip += 1;
                }
                FastOp::Generic => {
                    fallback_one!();
                }
            }
        }
    }
}
