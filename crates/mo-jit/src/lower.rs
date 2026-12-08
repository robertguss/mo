#![forbid(unsafe_code)]

mod fast_call;
mod ops;

use std::collections::{BTreeMap, HashMap};

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::immediates::Ieee64;
use cranelift_codegen::ir::{
    AbiParam, Block, Function, Inst, InstBuilder, MemFlagsData, SigRef, Signature, Type, Value,
    types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Module};
use mo_bytecode::{BytecodeFile, ConstantValue, FunctionDef, LoadError};
use mo_def::{Opcode, OperandAccess, OperandKind};

use crate::abi::{self, JitExit, Trap, frame_size_bytes};
use crate::number::{NumberHost, lower_number};
use crate::safepoint::{self, BasicBlock, Instruction, Scalar};

pub(crate) use fast_call::fast_function;

#[derive(Clone, Copy)]
struct BlockTargets {
    dispatch: Option<Block>,
    entry: Block,
    body: Block,
}

pub(crate) struct Lower<'a, 'b> {
    pub(crate) builder: FunctionBuilder<'a>,
    pub(crate) file: &'b BytecodeFile,
    pub(crate) def: &'b FunctionDef,
    pub(crate) function: u32,
    pub(crate) regs: Vec<Option<Variable>>,
    pub(crate) scalars: Vec<Option<Scalar>>,
    targets: BTreeMap<u32, BlockTargets>,
    pub(crate) readable: BTreeMap<u32, Vec<usize>>,
    ctx: Value,
    table: Value,
    pc: Value,
    initial_budget: Value,
    budget: Variable,
    pointer: Type,
    module: &'b mut JITModule,
    ids: &'b [Option<FuncId>],
    fast_ids: &'b [Option<FuncId>],
    sig_cache: HashMap<(Vec<Type>, Vec<Type>), SigRef>,
    cleared_refs: u128,
    pending_ref_ops: Vec<u32>,
    last_choice_tag: Option<(u32, Value)>,
}

pub(crate) fn function(
    ir: &mut Function,
    file: &BytecodeFile,
    function: u32,
    module: &mut JITModule,
    ids: &[Option<FuncId>],
    fast_ids: &[Option<FuncId>],
) -> Result<(), LoadError> {
    let target = module.target_config();
    let pointer = target.pointer_type();
    let def = &file.functions[function as usize];
    let scalars: Vec<_> = def
        .register_types
        .iter()
        .map(|&ty| Scalar::for_type(file, ty))
        .collect();
    let analysis = safepoint::analyze(file, function, &scalars)?;
    let mut fbc = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(ir, &mut fbc);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let &[ctx, table, pc, initial_budget] = builder.block_params(entry) else {
        return Err(safepoint::invalid(0));
    };
    let budget = builder.declare_var(types::I64);
    builder.def_var(budget, initial_budget);
    let regs = scalars
        .iter()
        .map(|scalar| {
            scalar
                .and_then(Scalar::native_type)
                .map(|ty| builder.declare_var(ty))
        })
        .collect();
    let mut targets = BTreeMap::new();
    for bb in &analysis.blocks {
        let dispatch = bb.dispatch.then(|| builder.create_block());
        let entry_block = builder.create_block();
        let body = builder.create_block();
        targets.insert(
            bb.entry_pc,
            BlockTargets {
                dispatch,
                entry: entry_block,
                body,
            },
        );
    }
    let mut lower = Lower {
        builder,
        file,
        def,
        function,
        regs,
        scalars,
        targets,
        readable: analysis.readable,
        ctx,
        table,
        pc,
        initial_budget,
        budget,
        pointer,
        module,
        ids,
        fast_ids,
        sig_cache: HashMap::new(),
        cleared_refs: 0,
        pending_ref_ops: Vec::new(),
        last_choice_tag: None,
    };
    lower.dispatch(&analysis.blocks);
    for bb in &analysis.blocks {
        lower.emit_block(bb)?;
    }
    lower.builder.seal_all_blocks();
    lower.builder.finalize(target);
    Ok(())
}

impl<'a> NumberHost<'a> for Lower<'a, '_> {
    fn builder_mut(&mut self) -> &mut FunctionBuilder<'a> {
        &mut self.builder
    }

    fn scalar_kind(&self, register: u32) -> Result<Option<Scalar>, LoadError> {
        self.scalar_kind(register)
    }

    fn use_reg(&mut self, register: u32) -> Result<Value, LoadError> {
        self.use_reg(register)
    }

    fn define(&mut self, register: u32, value: Value) -> Result<(), LoadError> {
        self.define(register, value)
    }

    fn helper_signature(&mut self, params: &[Type], returns: &[Type]) -> SigRef {
        self.helper_signature(params, returns)
    }

    fn helper(&mut self, offset: i32, sig: SigRef, args: &[Value]) -> Inst {
        self.helper(offset, sig, args)
    }

    fn guard_trap(&mut self, test: Value, pc: u32, budget: Value, readable: &[usize], trap: Trap) {
        self.guard_trap_cold(test, pc, budget, readable, trap);
    }
}

impl Lower<'_, '_> {
    fn dispatch(&mut self, blocks: &[BasicBlock]) {
        let invalid = self.builder.create_block();
        self.builder.set_cold_block(invalid);
        let dispatch_entries: Vec<(u32, Block)> = blocks
            .iter()
            .filter_map(|bb| {
                self.targets[&bb.entry_pc]
                    .dispatch
                    .map(|blk| (bb.entry_pc, blk))
            })
            .collect();
        if let &[(only_pc, target)] = dispatch_entries.as_slice() {
            let matched = self
                .builder
                .ins()
                .icmp_imm_s(IntCC::Equal, self.pc, i64::from(only_pc));
            self.builder.ins().brif(matched, target, &[], invalid, &[]);
        } else {
            let mut switch = Switch::new();
            for (pc, blk) in dispatch_entries {
                switch.set_entry(u128::from(pc), blk);
            }
            switch.emit(&mut self.builder, self.pc, invalid);
        }
        self.builder.switch_to_block(invalid);
        self.leave_value(self.pc, self.initial_budget, JitExit::Interpret);
    }

    fn emit_block(&mut self, bb: &BasicBlock) -> Result<(), LoadError> {
        let target = self.targets[&bb.entry_pc];
        let cost = bb.insts.len() as i64;
        let entry_readable = self.readable[&bb.entry_pc].clone();
        if let Some(dispatch_blk) = target.dispatch {
            self.builder.switch_to_block(dispatch_blk);
            let at = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(bb.entry_pc));
            self.guard_credit(at, self.initial_budget, cost, None);
            self.reload(&entry_readable);
            self.builder.ins().jump(target.body, &[]);
        }
        self.builder.switch_to_block(target.entry);
        let at = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(bb.entry_pc));
        let credit = self.builder.use_var(self.budget);
        self.guard_credit(at, credit, cost, Some(&entry_readable));
        self.builder.ins().jump(target.body, &[]);

        self.builder.switch_to_block(target.body);
        let entry_credit = self.builder.use_var(self.budget);
        self.cleared_refs = 0;
        self.pending_ref_ops.clear();
        self.last_choice_tag = None;

        let last_idx = bb.insts.len() - 1;
        for (idx, &pc) in bb.insts.iter().enumerate() {
            let inst = safepoint::instruction(self.def, pc)?;
            let rem_before = if idx == 0 {
                entry_credit
            } else {
                self.builder.ins().iadd_imm_s(entry_credit, -(idx as i64))
            };
            let rem_after = self
                .builder
                .ins()
                .iadd_imm_s(entry_credit, -((idx + 1) as i64));
            let prev_tag = self.last_choice_tag.take();
            let is_last = idx == last_idx;

            if is_last && self.control(&inst) {
                self.flush_ref_ops();
                self.builder.def_var(self.budget, rem_after);
                self.terminator(&inst, prev_tag)?;
                return Ok(());
            }
            if is_last && inst.opcode == Opcode::Ret {
                self.flush_ref_ops();
                let ret_reg = inst.operands[0] as usize;
                if self.scalars[ret_reg].is_some() {
                    self.spill(&[ret_reg]);
                }
                self.return_from_vm(pc, rem_before);
                return Ok(());
            }
            if is_last && inst.opcode == Opcode::Call {
                self.flush_ref_ops();
                self.lower_call(&inst, pc, rem_before)?;
                return Ok(());
            }
            if is_last && self.is_interpret_terminator(&inst) {
                self.flush_ref_ops();
                let readable = self.readable[&pc].clone();
                self.spill(&readable);
                self.leave(pc, rem_before, JitExit::Interpret);
                return Ok(());
            }
            if is_last && matches!(inst.opcode, Opcode::Host | Opcode::Sim) {
                self.flush_ref_ops();
                let readable = self.readable[&pc].clone();
                self.spill(&readable);
                let new_budget = self.vm_step(pc, rem_before);
                self.builder.def_var(self.budget, new_budget);
                self.reload_written(&inst);
                self.jump(inst.next)?;
                return Ok(());
            }
            if is_last && inst.opcode == Opcode::TailCall && inst.operands[0] == self.function {
                self.flush_ref_ops();
                let readable = self.readable[&pc].clone();
                self.spill(&readable);
                let new_budget = self.vm_step(pc, rem_before);
                self.builder.def_var(self.budget, new_budget);
                let regs = self.readable[&0].clone();
                self.reload(&regs);
                self.jump(0)?;
                return Ok(());
            }

            if !(self.try_ref_queue(&inst)?
                || self.try_scalar(&inst, pc, rem_after)?
                || self.try_direct_op(&inst, pc, rem_before, rem_after)?)
            {
                self.flush_ref_ops();
                self.cleared_refs = 0;
                let readable = self.readable[&pc].clone();
                self.spill_operands(&inst, pc, &readable);
                let _ = self.vm_step(pc, rem_before);
                self.reload_written(&inst);
            }

            if is_last {
                self.flush_ref_ops();
                self.builder.def_var(self.budget, rem_after);
                self.jump(inst.next)?;
            }
        }
        Ok(())
    }

    fn is_interpret_terminator(&self, inst: &Instruction<'_>) -> bool {
        let self_tail = inst.opcode == Opcode::TailCall && inst.operands[0] == self.function;
        matches!(
            inst.opcode,
            Opcode::CallClosure | Opcode::TailCallClosure | Opcode::Stop | Opcode::Fail
        ) || (inst.opcode == Opcode::TailCall && !self_tail)
    }

    fn try_ref_queue(&mut self, inst: &Instruction<'_>) -> Result<bool, LoadError> {
        let a = inst.operands;
        match inst.opcode {
            Opcode::Clear => {
                let reg = a[0];
                if self.scalar_kind(reg)?.is_some() {
                    return Ok(true);
                }
                if reg >= 0x7fff {
                    return Ok(false);
                }
                if reg < 128 {
                    let bit = 1u128 << reg;
                    if self.cleared_refs & bit != 0 {
                        return Ok(true);
                    }
                    self.cleared_refs |= bit;
                }
                if let Some(last) = self.pending_ref_ops.last_mut()
                    && (*last >> 30) == 0
                    && ((*last >> 15) & 0x7fff) == 0x7fff
                {
                    *last = (*last & 0x7fff) | (reg << 15);
                } else {
                    self.pending_ref_ops.push((0x7fff << 15) | reg);
                }
                Ok(true)
            }
            Opcode::Move if self.scalar_kind(a[0])?.is_none() => {
                let (dst, src) = (a[0], a[1]);
                if dst >= 0x7fff || src >= 0x7fff {
                    return Ok(false);
                }
                self.mark_ref_written(dst);
                self.mark_ref_written(src);
                self.pending_ref_ops.push((1 << 30) | (dst << 15) | src);
                Ok(true)
            }
            Opcode::Dup if self.scalar_kind(a[0])?.is_none() => {
                let (dst, src) = (a[0], a[1]);
                if dst >= 0x7fff || src >= 0x7fff {
                    return Ok(false);
                }
                self.mark_ref_written(dst);
                self.pending_ref_ops.push((2 << 30) | (dst << 15) | src);
                Ok(true)
            }
            Opcode::Drop if self.scalar_kind(a[0])?.is_none() => {
                let reg = a[0];
                if reg >= 0x7fff {
                    return Ok(false);
                }
                self.mark_ref_written(reg);
                self.pending_ref_ops.push((3 << 30) | reg);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn flush_ref_ops(&mut self) {
        if self.pending_ref_ops.is_empty() {
            return;
        }
        let ops = std::mem::take(&mut self.pending_ref_ops);
        self.emit_ref_ops(&ops);
    }

    fn emit_ref_ops(&mut self, ops: &[u32]) {
        if ops.is_empty() {
            return;
        }
        let compacted = compact_ref_ops(ops);
        let sig = self.helper_signature(&[types::I32, types::I32, types::I32, types::I32], &[]);
        for chunk in compacted.chunks(4) {
            let w0 = self.builder.ins().iconst(types::I32, i64::from(chunk[0]));
            let w1 = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(chunk.get(1).copied().unwrap_or(0)));
            let w2 = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(chunk.get(2).copied().unwrap_or(0)));
            let w3 = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(chunk.get(3).copied().unwrap_or(0)));
            self.helper(abi::REF_OPS4, sig, &[w0, w1, w2, w3]);
        }
    }

    pub(crate) fn mark_ref_written(&mut self, reg: u32) {
        if reg < 128 {
            self.cleared_refs &= !(1u128 << reg);
        }
    }

    fn try_scalar(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_after: Value,
    ) -> Result<bool, LoadError> {
        let a = inst.operands;
        match inst.opcode {
            Opcode::Move | Opcode::Dup => match self.scalar_kind(a[0])? {
                Some(Scalar::Unit) => return Ok(true),
                Some(_) => {
                    let value = self.use_reg(a[1])?;
                    self.define(a[0], value)?;
                    return Ok(true);
                }
                None => return Ok(false),
            },
            Opcode::Drop => return Ok(self.scalar_kind(a[0])?.is_some()),
            Opcode::Const => return self.constant(a[0], a[1]),
            Opcode::MakeCase if a.len() == 3 => {
                if self.scalar_kind(a[0])? != Some(Scalar::Bits32) {
                    return Ok(false);
                }
                let tag = self.builder.ins().iconst(types::I32, i64::from(a[2]));
                self.define(a[0], tag)?;
                return Ok(true);
            }
            _ => {}
        }
        let readable = self.readable[&pc].clone();
        lower_number(self, inst, pc, rem_after, &readable)
    }

    fn constant(&mut self, register: u32, constant: u32) -> Result<bool, LoadError> {
        let Some(kind) = self.scalar_kind(register)? else {
            return Ok(false);
        };
        let c = self
            .file
            .constants
            .get(constant as usize)
            .ok_or_else(|| safepoint::invalid(constant))?;
        let ConstantValue::Immediate64(bytes) = c.value else {
            return Ok(false);
        };
        let bits = i64::from_le_bytes(bytes);
        let value = match kind {
            Scalar::Unit => return Ok(true),
            Scalar::Float => self.builder.ins().f64const(Ieee64::with_bits(bits as u64)),
            Scalar::Bits8 => self
                .builder
                .ins()
                .iconst(types::I8, i64::from(bytes[0] as i8)),
            Scalar::Bits32 => self
                .builder
                .ins()
                .iconst(types::I32, i64::from(bits as i32)),
            Scalar::Bits64 => self.builder.ins().iconst(types::I64, bits),
        };
        self.define(register, value)?;
        Ok(true)
    }

    fn control(&self, inst: &Instruction<'_>) -> bool {
        match inst.opcode {
            Opcode::Jump | Opcode::Branch | Opcode::Switch => true,
            Opcode::TailCall => {
                inst.operands[0] == self.function && self.scalars.iter().all(Option::is_some)
            }
            _ => false,
        }
    }

    fn terminator(
        &mut self,
        inst: &Instruction<'_>,
        prev_tag: Option<(u32, Value)>,
    ) -> Result<(), LoadError> {
        let a = inst.operands;
        match inst.opcode {
            Opcode::Jump => self.jump(a[0])?,
            Opcode::Branch => {
                let condition = self.use_reg(a[0])?;
                let yes = self.block(a[1])?;
                let no = self.block(a[2])?;
                self.builder.ins().brif(condition, yes, &[], no, &[]);
            }
            Opcode::Switch => {
                if a.len() == 2 {
                    self.jump(a[1])?;
                    return Ok(());
                }
                let tag = if let Some((reg, tag_val)) = prev_tag
                    && reg == a[0]
                {
                    tag_val
                } else if self.scalar_kind(a[0])? == Some(Scalar::Bits32) {
                    self.use_reg(a[0])?
                } else {
                    let reg = self.builder.ins().iconst(types::I32, i64::from(a[0]));
                    let sig = self.helper_signature(&[types::I32], &[types::I32]);
                    let call = self.helper(abi::CASE_TAG, sig, &[reg]);
                    self.builder.inst_results(call)[0]
                };
                if a.len() == 3 {
                    let is_one = self.builder.ins().icmp_imm_s(IntCC::NotEqual, tag, 0);
                    let t0 = self.block(a[1])?;
                    let t1 = self.block(a[2])?;
                    self.builder.ins().brif(is_one, t1, &[], t0, &[]);
                    return Ok(());
                }
                let mut switch = Switch::new();
                let first = *a.get(1).ok_or_else(|| safepoint::invalid(inst.next))?;
                for (i, &target) in a[1..].iter().enumerate() {
                    switch.set_entry(i as u128, self.block(target)?);
                }
                let default = self.block(first)?;
                switch.emit(&mut self.builder, tag, default);
            }
            Opcode::TailCall => {
                let mut parameters = Vec::new();
                for (index, &register) in a[1..].iter().enumerate() {
                    if self.scalar_kind(register)? != Some(Scalar::Unit) {
                        parameters.push((index as u32, self.use_reg(register)?));
                    }
                }
                for (reg, val) in parameters {
                    self.define(reg, val)?;
                }
                self.jump(0)?;
            }
            _ => return Err(safepoint::invalid(inst.next)),
        }
        Ok(())
    }

    fn lower_call(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_before: Value,
    ) -> Result<(), LoadError> {
        let callee_idx = inst.operands[1];
        if self.try_inline_set_has_call(inst, pc, rem_before)? {
            return Ok(());
        }
        if self.try_map_update_leaf_call(inst, pc, rem_before)? {
            return Ok(());
        }
        if let Some(fast_id) = self.fast_ids.get(callee_idx as usize).copied().flatten() {
            return self.fast_direct_call(fast_id, callee_idx, inst, pc, rem_before);
        }
        if let Some(id) = self.ids.get(callee_idx as usize).copied().flatten() {
            let readable = self.readable[&pc].clone();
            self.spill(&readable);
            return self.direct_call(id, inst, pc, rem_before);
        }
        let readable = self.readable[&pc].clone();
        self.spill(&readable);
        self.leave(pc, rem_before, JitExit::Interpret);
        Ok(())
    }

    fn fast_direct_call(
        &mut self,
        fast_id: FuncId,
        callee_idx: u32,
        inst: &Instruction<'_>,
        pc: u32,
        rem_before: Value,
    ) -> Result<(), LoadError> {
        let depth_sig = self.helper_signature(&[], &[types::I64]);
        let depth_call = self.helper(abi::FAST_DEPTH_LEFT, depth_sig, &[]);
        let depth_left = self.builder.inst_results(depth_call)[0];
        let stack_call = self.helper(abi::FAST_STACK_LEFT, depth_sig, &[]);
        let stack_left = self.builder.inst_results(stack_call)[0];
        let callee_def = &self.file.functions[callee_idx as usize];
        let callee_bytes = frame_size_bytes(callee_def.register_types.len()) as i64;

        let no_depth = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThanOrEqual, depth_left, 0);
        let no_stack =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::SignedLessThan, stack_left, callee_bytes);
        let limit_hit = self.builder.ins().bor(no_depth, no_stack);
        let fallback = self.builder.create_block();
        let go = self.builder.create_block();
        self.builder.set_cold_block(fallback);
        self.builder.ins().brif(limit_hit, fallback, &[], go, &[]);

        self.builder.switch_to_block(fallback);
        let readable = self.readable[&pc].clone();
        self.spill(&readable);
        self.leave(pc, rem_before, JitExit::Interpret);

        self.builder.switch_to_block(go);
        let rem_after_call = self.builder.ins().iadd_imm_s(rem_before, -1);
        let next_depth = self.builder.ins().iadd_imm_s(depth_left, -1);
        let next_stack = self.builder.ins().iadd_imm_s(stack_left, -callee_bytes);
        let mut args = vec![self.ctx, self.table, rem_after_call, next_depth, next_stack];
        for &arg_reg in &inst.operands[2..] {
            if self.scalar_kind(arg_reg)? != Some(Scalar::Unit) {
                args.push(self.use_reg(arg_reg)?);
            }
        }
        let callee_ref = self.module.declare_func_in_func(fast_id, self.builder.func);
        let call = self.builder.ins().call(callee_ref, &args);
        let results = self.builder.inst_results(call);
        let new_budget = results[0];
        let ret_bits = results[1];

        let unwound = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, new_budget, 0);
        let unwind_blk = self.builder.create_block();
        let cont = self.builder.create_block();
        self.builder.set_cold_block(unwind_blk);
        self.builder.ins().brif(unwound, unwind_blk, &[], cont, &[]);

        self.builder.switch_to_block(unwind_blk);
        self.spill(&readable);
        let pc_val = self.builder.ins().iconst(types::I32, i64::from(pc));
        let dst_val = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(inst.operands[0]));
        let res_val = self.builder.ins().iconst(types::I32, i64::from(inst.next));
        let fin_sig = self.helper_signature(&[types::I32, types::I32, types::I32], &[types::I32]);
        let fin = self.helper(abi::UNWIND_FINISH, fin_sig, &[pc_val, dst_val, res_val]);
        let status = self.builder.inst_results(fin)[0];
        self.builder.ins().return_(&[status]);

        self.builder.switch_to_block(cont);
        self.define_from_bits(inst.operands[0], ret_bits)?;
        self.builder.def_var(self.budget, new_budget);
        self.jump(inst.next)
    }

    pub(crate) fn direct_call(
        &mut self,
        target: FuncId,
        inst: &Instruction<'_>,
        pc: u32,
        budget: Value,
    ) -> Result<(), LoadError> {
        let credit = self.vm_step(pc, budget);
        let start = self.builder.ins().iconst(types::I32, 0);
        let callee = self.module.declare_func_in_func(target, self.builder.func);
        let call = self
            .builder
            .ins()
            .call(callee, &[self.ctx, self.table, start, credit]);
        let status = self.builder.inst_results(call)[0];
        let failed = self.builder.create_block();
        let returned = self.builder.create_block();
        self.builder.set_cold_block(failed);
        self.builder.ins().brif(status, failed, &[], returned, &[]);
        self.builder.switch_to_block(failed);
        self.builder.ins().return_(&[status]);
        self.builder.switch_to_block(returned);
        let sig = self.helper_signature(&[], &[types::I64]);
        let call = self.helper(abi::CREDIT, sig, &[]);
        let credit = self.builder.inst_results(call)[0];
        self.builder.def_var(self.budget, credit);
        self.reload_written(inst);
        self.jump(inst.next)
    }

    fn spill_operands(&mut self, inst: &Instruction<'_>, pc: u32, readable: &[usize]) {
        let info = inst.opcode.info();
        let mut regs: Vec<_> = inst
            .operands
            .iter()
            .enumerate()
            .filter_map(|(i, &r)| {
                let arg = if i < usize::from(info.fixed_count) {
                    info.fixed[i]
                } else {
                    info.variable
                };
                (arg.kind == OperandKind::Register
                    && !matches!(arg.access, OperandAccess::Write | OperandAccess::TokenWrite))
                .then_some(r as usize)
            })
            .collect();
        regs.extend(
            self.file.debug[self.function as usize]
                .names
                .iter()
                .filter_map(|name| {
                    (name.code_start <= pc && pc < name.code_end).then_some(name.reg as usize)
                }),
        );
        regs.sort_unstable();
        regs.dedup();
        regs.retain(|r| readable.binary_search(r).is_ok());
        self.spill(&regs);
    }

    fn reload_written(&mut self, inst: &Instruction<'_>) {
        let info = inst.opcode.info();
        for (i, arg) in info.fixed[..usize::from(info.fixed_count)]
            .iter()
            .enumerate()
        {
            let r = inst.operands[i] as usize;
            if arg.access == OperandAccess::Write && self.scalars[r].is_some() {
                self.reload(&[r]);
            }
        }
    }

    fn guard_credit(
        &mut self,
        pc: Value,
        budget: Value,
        required: i64,
        readable: Option<&[usize]>,
    ) {
        let insufficient = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, budget, required);
        let run = self.builder.create_block();
        let paused = self.builder.create_block();
        self.builder.set_cold_block(paused);
        self.builder.ins().brif(insufficient, paused, &[], run, &[]);
        self.builder.switch_to_block(paused);
        if let Some(readable) = readable {
            self.spill(readable);
        }
        self.leave_value(pc, budget, JitExit::Interpret);
        self.builder.switch_to_block(run);
    }

    pub(crate) fn guard_oom(&mut self, err: Value, pc: u32, rem_after: Value) {
        let failed = self.builder.ins().icmp_imm_s(IntCC::NotEqual, err, 0);
        let oom_blk = self.builder.create_block();
        let ok_blk = self.builder.create_block();
        self.builder.set_cold_block(oom_blk);
        self.builder.ins().brif(failed, oom_blk, &[], ok_blk, &[]);
        self.builder.switch_to_block(oom_blk);
        let readable = self.readable[&pc].clone();
        self.spill(&readable);
        let at = self.builder.ins().iconst(types::I32, i64::from(pc));
        let sig = self.helper_signature(&[types::I32, types::I64], &[]);
        self.helper(abi::OOM, sig, &[at, rem_after]);
        let status = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(JitExit::Trap as u32));
        self.builder.ins().return_(&[status]);
        self.builder.switch_to_block(ok_blk);
    }

    fn guard_trap_cold(
        &mut self,
        test: Value,
        pc: u32,
        budget: Value,
        readable: &[usize],
        trap: Trap,
    ) {
        let fail = self.builder.create_block();
        let pass = self.builder.create_block();
        self.builder.set_cold_block(fail);
        self.builder.ins().brif(test, fail, &[], pass, &[]);
        self.builder.switch_to_block(fail);
        let pending = self.pending_ref_ops.clone();
        self.emit_ref_ops(&pending);
        self.spill(readable);
        let at = self.builder.ins().iconst(types::I32, i64::from(pc));
        let reason = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(trap as u32));
        let sig = self.helper_signature(&[types::I32, types::I64, types::I32], &[]);
        self.helper(abi::TRAP, sig, &[at, budget, reason]);
        let status = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(JitExit::Trap as u32));
        self.builder.ins().return_(&[status]);
        self.builder.switch_to_block(pass);
    }

    pub(crate) fn block(&self, pc: u32) -> Result<Block, LoadError> {
        self.targets
            .get(&pc)
            .map(|e| e.entry)
            .ok_or_else(|| safepoint::invalid(pc))
    }

    pub(crate) fn jump(&mut self, pc: u32) -> Result<(), LoadError> {
        let target = self.block(pc)?;
        self.builder.ins().jump(target, &[]);
        Ok(())
    }

    pub(crate) fn scalar_kind(&self, register: u32) -> Result<Option<Scalar>, LoadError> {
        self.scalars
            .get(register as usize)
            .copied()
            .ok_or_else(|| safepoint::invalid(register))
    }

    pub(crate) fn use_reg(&mut self, register: u32) -> Result<Value, LoadError> {
        let variable = self
            .regs
            .get(register as usize)
            .copied()
            .flatten()
            .ok_or_else(|| safepoint::invalid(register))?;
        Ok(self.builder.use_var(variable))
    }

    pub(crate) fn use_reg_bits(&mut self, register: u32) -> Result<Value, LoadError> {
        match self.scalar_kind(register)? {
            Some(Scalar::Unit) => Ok(self.builder.ins().iconst(types::I64, 0)),
            Some(Scalar::Bits8 | Scalar::Bits32) => {
                let val = self.use_reg(register)?;
                Ok(self.builder.ins().uextend(types::I64, val))
            }
            Some(Scalar::Float) => {
                let val = self.use_reg(register)?;
                Ok(self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), val))
            }
            Some(Scalar::Bits64) => self.use_reg(register),
            None => Err(safepoint::invalid(register)),
        }
    }

    pub(crate) fn define(&mut self, register: u32, value: Value) -> Result<(), LoadError> {
        let variable = self
            .regs
            .get(register as usize)
            .copied()
            .flatten()
            .ok_or_else(|| safepoint::invalid(register))?;
        self.builder.def_var(variable, value);
        Ok(())
    }

    pub(crate) fn define_from_bits(&mut self, register: u32, bits: Value) -> Result<(), LoadError> {
        match self.scalar_kind(register)? {
            Some(Scalar::Unit) => Ok(()),
            Some(Scalar::Bits8) => {
                let v = self.builder.ins().ireduce(types::I8, bits);
                self.define(register, v)
            }
            Some(Scalar::Bits32) => {
                let v = self.builder.ins().ireduce(types::I32, bits);
                self.define(register, v)
            }
            Some(Scalar::Float) => {
                let v = self
                    .builder
                    .ins()
                    .bitcast(types::F64, MemFlagsData::new(), bits);
                self.define(register, v)
            }
            Some(Scalar::Bits64) => self.define(register, bits),
            None => Err(safepoint::invalid(register)),
        }
    }

    fn reload(&mut self, readable: &[usize]) {
        let load = self.helper_signature(&[types::I32], &[types::I64]);
        for &r in readable {
            let Some(variable) = self.regs[r] else {
                continue;
            };
            let reg = self.builder.ins().iconst(types::I32, r as i64);
            let call = self.helper(abi::LOAD, load, &[reg]);
            let bits = self.builder.inst_results(call)[0];
            let val = match self.scalars[r] {
                Some(Scalar::Bits8) => self.builder.ins().ireduce(types::I8, bits),
                Some(Scalar::Bits32) => self.builder.ins().ireduce(types::I32, bits),
                Some(Scalar::Float) => {
                    self.builder
                        .ins()
                        .bitcast(types::F64, MemFlagsData::new(), bits)
                }
                _ => bits,
            };
            self.builder.def_var(variable, val);
        }
    }

    pub(crate) fn spill(&mut self, readable: &[usize]) {
        if readable.is_empty() {
            return;
        }
        let sig = self.helper_signature(
            &[types::I64, types::I64, types::I64, types::I64, types::I64],
            &[],
        );
        for chunk in readable.chunks(4) {
            let mut packed = u64::MAX;
            let zero = self.builder.ins().iconst(types::I64, 0);
            let mut vals = [zero; 4];
            for (slot, &r) in chunk.iter().enumerate() {
                let shift = slot * 16;
                packed &= !(0xffffu64 << shift);
                packed |= (r as u64) << shift;
                vals[slot] = if let Some(variable) = self.regs[r] {
                    let val = self.builder.use_var(variable);
                    match self.builder.func.dfg.value_type(val) {
                        types::I8 | types::I32 => self.builder.ins().uextend(types::I64, val),
                        types::F64 => {
                            self.builder
                                .ins()
                                .bitcast(types::I64, MemFlagsData::new(), val)
                        }
                        _ => val,
                    }
                } else {
                    zero
                };
            }
            let regs_arg = self.builder.ins().iconst(types::I64, packed as i64);
            self.helper(
                abi::SPILL4,
                sig,
                &[regs_arg, vals[0], vals[1], vals[2], vals[3]],
            );
        }
    }

    pub(crate) fn leave(&mut self, pc: u32, budget: Value, exit: JitExit) {
        let at = self.builder.ins().iconst(types::I32, i64::from(pc));
        self.leave_value(at, budget, exit);
    }

    fn leave_value(&mut self, pc: Value, budget: Value, exit: JitExit) {
        let status = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(exit as u32));
        let sig = self.helper_signature(&[types::I32, types::I64, types::I32], &[]);
        self.helper(abi::LEAVE, sig, &[pc, budget, status]);
        self.builder.ins().return_(&[status]);
    }

    pub(crate) fn helper_signature(&mut self, params: &[Type], returns: &[Type]) -> SigRef {
        let key = (params.to_vec(), returns.to_vec());
        if let Some(&sig) = self.sig_cache.get(&key) {
            return sig;
        }
        let mut signature = Signature::new(self.builder.func.signature.call_conv);
        signature.params.push(AbiParam::new(self.pointer));
        signature
            .params
            .extend(params.iter().copied().map(AbiParam::new));
        signature
            .returns
            .extend(returns.iter().copied().map(AbiParam::new));
        let sig = self.builder.import_signature(signature);
        self.sig_cache.insert(key, sig);
        sig
    }

    pub(crate) fn helper(&mut self, offset: i32, sig: SigRef, args: &[Value]) -> Inst {
        let addr =
            self.builder
                .ins()
                .load(self.pointer, MemFlagsData::trusted(), self.table, offset);
        let mut arguments = Vec::with_capacity(1 + args.len());
        arguments.push(self.ctx);
        arguments.extend_from_slice(args);
        self.builder.ins().call_indirect(sig, addr, &arguments)
    }

    pub(crate) fn vm_step(&mut self, pc: u32, budget: Value) -> Value {
        let at = self.builder.ins().iconst(types::I32, i64::from(pc));
        let sig = self.helper_signature(&[types::I32, types::I64], &[types::I64]);
        let call = self.helper(abi::STEP, sig, &[at, budget]);
        let credit = self.builder.inst_results(call)[0];
        let exit = self.builder.create_block();
        let cont = self.builder.create_block();
        self.builder.set_cold_block(exit);
        let stopped = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, credit, 0);
        self.builder.ins().brif(stopped, exit, &[], cont, &[]);
        self.builder.switch_to_block(exit);
        let code = self.builder.ins().ineg(credit);
        let code = self.builder.ins().iadd_imm_s(code, -1);
        let code = self.builder.ins().ireduce(types::I32, code);
        self.builder.ins().return_(&[code]);
        self.builder.switch_to_block(cont);
        credit
    }

    fn return_from_vm(&mut self, pc: u32, budget: Value) {
        self.vm_step(pc, budget);
        let returned = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(JitExit::Returned as u32));
        self.builder.ins().return_(&[returned]);
    }
}

fn compact_ref_ops(raw: &[u32]) -> Vec<u32> {
    #[derive(Clone, Copy)]
    enum Op {
        Clear(u32),
        Move(u32, u32),
        Dup(u32, u32),
        Drop(u32),
    }
    let mut list = Vec::with_capacity(raw.len() * 2);
    for &w in raw {
        match w >> 30 {
            0 => {
                let r0 = w & 0x7fff;
                if r0 != 0x7fff {
                    list.push(Op::Clear(r0));
                }
                let r1 = (w >> 15) & 0x7fff;
                if r1 != 0x7fff {
                    list.push(Op::Clear(r1));
                }
            }
            1 => list.push(Op::Move((w >> 15) & 0x7fff, w & 0x7fff)),
            2 => list.push(Op::Dup((w >> 15) & 0x7fff, w & 0x7fff)),
            _ => list.push(Op::Drop(w & 0x7fff)),
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        let mut next = Vec::with_capacity(list.len());
        let mut i = 0;
        while i < list.len() {
            if i + 3 < list.len()
                && let (Op::Move(t1, s), Op::Clear(c1), Op::Move(d, t2), Op::Clear(c2)) =
                    (list[i], list[i + 1], list[i + 2], list[i + 3])
                && t1 == t2
                && c1 == s
                && c2 == t1
                && t1 != s
                && t1 != d
                && d != s
            {
                next.push(Op::Move(d, s));
                next.push(Op::Clear(s));
                next.push(Op::Clear(t1));
                i += 4;
                changed = true;
                continue;
            }
            if i + 2 < list.len()
                && let (Op::Move(t1, s), Op::Move(d, t2), Op::Clear(c)) =
                    (list[i], list[i + 1], list[i + 2])
                && t1 == t2
                && c == t1
                && t1 != s
                && t1 != d
                && d != s
            {
                next.push(Op::Move(d, s));
                next.push(Op::Clear(t1));
                i += 3;
                changed = true;
                continue;
            }
            next.push(list[i]);
            i += 1;
        }
        list = next;
    }
    let mut out: Vec<u32> = Vec::with_capacity(list.len());
    for op in list {
        match op {
            Op::Clear(r) => {
                if let Some(last) = out.last_mut()
                    && (*last >> 30) == 0
                    && ((*last >> 15) & 0x7fff) == 0x7fff
                {
                    *last = (*last & 0x7fff) | (r << 15);
                } else {
                    out.push((0x7fff << 15) | r);
                }
            }
            Op::Move(d, s) => out.push((1 << 30) | (d << 15) | s),
            Op::Dup(d, s) => out.push((2 << 30) | (d << 15) | s),
            Op::Drop(r) => out.push((3 << 30) | r),
        }
    }
    out
}
