#![forbid(unsafe_code)]

use std::collections::BTreeMap;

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
use mo_def::Opcode;

use crate::abi::{self, Trap, UnwindKind, frame_size_bytes};
use crate::number::{NumberHost, lower_number};
use crate::safepoint::{self, BasicBlock, Instruction, Scalar};

struct FastLower<'a, 'b> {
    builder: FunctionBuilder<'a>,
    file: &'b BytecodeFile,
    def: &'b FunctionDef,
    function: u32,
    frame_bytes: u32,
    regs: Vec<Option<Variable>>,
    scalars: Vec<Option<Scalar>>,
    blocks: BTreeMap<u32, Block>,
    readable: BTreeMap<u32, Vec<usize>>,
    ctx: Value,
    table: Value,
    budget: Variable,
    depth_left: Value,
    stack_left: Value,
    pointer: Type,
    module: &'b mut JITModule,
    fast_ids: &'b [Option<FuncId>],
}

pub(crate) fn fast_function(
    ir: &mut Function,
    file: &BytecodeFile,
    function: u32,
    module: &mut JITModule,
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
    let params = builder.block_params(entry).to_vec();
    if params.len() < 5 {
        return Err(safepoint::invalid(0));
    }
    let ctx = params[0];
    let table = params[1];
    let initial_budget = params[2];
    let depth_left = params[3];
    let stack_left = params[4];
    let budget = builder.declare_var(types::I64);
    builder.def_var(budget, initial_budget);
    let regs: Vec<_> = scalars
        .iter()
        .map(|scalar| {
            scalar
                .and_then(Scalar::native_type)
                .map(|ty| builder.declare_var(ty))
        })
        .collect();
    let mut p_idx = 5;
    for (r, &var) in regs.iter().take(def.parameters.len()).enumerate() {
        if let Some(var) = var {
            let val = *params
                .get(p_idx)
                .ok_or_else(|| safepoint::invalid(r as u32))?;
            builder.def_var(var, val);
            p_idx += 1;
        }
    }
    let mut blocks = BTreeMap::new();
    for bb in &analysis.blocks {
        blocks.insert(bb.entry_pc, builder.create_block());
    }
    let start = blocks[&0];
    builder.ins().jump(start, &[]);
    let frame_bytes = frame_size_bytes(def.register_types.len()) as u32;
    let mut lower = FastLower {
        builder,
        file,
        def,
        function,
        frame_bytes,
        regs,
        scalars,
        blocks,
        readable: analysis.readable,
        ctx,
        table,
        budget,
        depth_left,
        stack_left,
        pointer,
        module,
        fast_ids,
    };
    for bb in &analysis.blocks {
        lower.emit_block(bb)?;
    }
    lower.builder.seal_all_blocks();
    lower.builder.finalize(target);
    Ok(())
}

impl<'a> NumberHost<'a> for FastLower<'a, '_> {
    fn builder_mut(&mut self) -> &mut FunctionBuilder<'a> {
        &mut self.builder
    }

    fn scalar_kind(&self, register: u32) -> Result<Option<Scalar>, LoadError> {
        self.scalars
            .get(register as usize)
            .copied()
            .ok_or_else(|| safepoint::invalid(register))
    }

    fn use_reg(&mut self, register: u32) -> Result<Value, LoadError> {
        let variable = self
            .regs
            .get(register as usize)
            .copied()
            .flatten()
            .ok_or_else(|| safepoint::invalid(register))?;
        Ok(self.builder.use_var(variable))
    }

    fn define(&mut self, register: u32, value: Value) -> Result<(), LoadError> {
        let variable = self
            .regs
            .get(register as usize)
            .copied()
            .flatten()
            .ok_or_else(|| safepoint::invalid(register))?;
        self.builder.def_var(variable, value);
        Ok(())
    }

    fn helper_signature(&mut self, params: &[Type], returns: &[Type]) -> SigRef {
        self.helper_signature(params, returns)
    }

    fn helper(&mut self, offset: i32, sig: SigRef, args: &[Value]) -> Inst {
        self.helper(offset, sig, args)
    }

    fn guard_trap(&mut self, test: Value, pc: u32, budget: Value, readable: &[usize], trap: Trap) {
        let fail = self.builder.create_block();
        let pass = self.builder.create_block();
        self.builder.set_cold_block(fail);
        self.builder.ins().brif(test, fail, &[], pass, &[]);
        self.builder.switch_to_block(fail);
        self.unwind_start(pc, budget, readable, UnwindKind::from_trap(trap));
        self.builder.switch_to_block(pass);
    }
}

impl FastLower<'_, '_> {
    fn emit_block(&mut self, bb: &BasicBlock) -> Result<(), LoadError> {
        let blk = self.blocks[&bb.entry_pc];
        self.builder.switch_to_block(blk);
        let entry_credit = self.builder.use_var(self.budget);
        let cost = bb.insts.len() as i64;
        let entry_readable = self.readable[&bb.entry_pc].clone();
        self.guard_credit(bb.entry_pc, entry_credit, cost, &entry_readable);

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
            let is_last = idx == last_idx;

            if is_last && matches!(inst.opcode, Opcode::Jump | Opcode::Branch | Opcode::Switch) {
                self.builder.def_var(self.budget, rem_after);
                self.terminator(&inst)?;
                return Ok(());
            }
            if is_last && inst.opcode == Opcode::TailCall {
                self.builder.def_var(self.budget, rem_after);
                let mut params = Vec::new();
                for (index, &reg) in inst.operands[1..].iter().enumerate() {
                    if self.scalar_kind(reg)? != Some(Scalar::Unit) {
                        params.push((index as u32, self.use_reg(reg)?));
                    }
                }
                for (reg, val) in params {
                    self.define(reg, val)?;
                }
                let start = self.blocks[&0];
                self.builder.ins().jump(start, &[]);
                return Ok(());
            }
            if is_last && inst.opcode == Opcode::Ret {
                let ret_bits = self.use_reg_bits(inst.operands[0])?;
                self.builder.ins().return_(&[rem_after, ret_bits]);
                return Ok(());
            }
            if is_last && inst.opcode == Opcode::Call {
                self.lower_call(&inst, pc, rem_before)?;
                return Ok(());
            }

            if !self.lower_scalar(&inst, pc, rem_after)? {
                return Err(safepoint::invalid(pc));
            }
            if is_last {
                self.builder.def_var(self.budget, rem_after);
                let next = self.blocks[&inst.next];
                self.builder.ins().jump(next, &[]);
            }
        }
        Ok(())
    }

    fn lower_scalar(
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
                    let v = self.use_reg(a[1])?;
                    self.define(a[0], v)?;
                    return Ok(true);
                }
                None => return Ok(false),
            },
            Opcode::Drop | Opcode::Clear => return Ok(true),
            Opcode::Const => {
                let Some(kind) = self.scalar_kind(a[0])? else {
                    return Ok(false);
                };
                let c = self
                    .file
                    .constants
                    .get(a[1] as usize)
                    .ok_or_else(|| safepoint::invalid(a[1]))?;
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
                self.define(a[0], value)?;
                return Ok(true);
            }
            Opcode::MakeCase if a.len() == 3 => {
                let tag = self.builder.ins().iconst(types::I32, i64::from(a[2]));
                self.define(a[0], tag)?;
                return Ok(true);
            }
            _ => {}
        }
        let readable = self.readable[&pc].clone();
        lower_number(self, inst, pc, rem_after, &readable)
    }

    fn terminator(&mut self, inst: &Instruction<'_>) -> Result<(), LoadError> {
        let a = inst.operands;
        match inst.opcode {
            Opcode::Jump => {
                let target = self.block(a[0])?;
                self.builder.ins().jump(target, &[]);
            }
            Opcode::Branch => {
                let cond = self.use_reg(a[0])?;
                let yes = self.block(a[1])?;
                let no = self.block(a[2])?;
                self.builder.ins().brif(cond, yes, &[], no, &[]);
            }
            Opcode::Switch => {
                if a.len() == 2 {
                    let target = self.block(a[1])?;
                    self.builder.ins().jump(target, &[]);
                    return Ok(());
                }
                let tag = self.use_reg(a[0])?;
                let mut switch = Switch::new();
                let first = *a.get(1).ok_or_else(|| safepoint::invalid(inst.next))?;
                for (i, &target) in a[1..].iter().enumerate() {
                    switch.set_entry(i as u128, self.block(target)?);
                }
                let default = self.block(first)?;
                switch.emit(&mut self.builder, tag, default);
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
        let fast_id = self
            .fast_ids
            .get(callee_idx as usize)
            .copied()
            .flatten()
            .ok_or_else(|| safepoint::invalid(pc))?;
        let callee_def = &self.file.functions[callee_idx as usize];
        let callee_bytes = frame_size_bytes(callee_def.register_types.len()) as i64;
        let readable = self.readable[&pc].clone();

        let no_depth =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::SignedLessThanOrEqual, self.depth_left, 0);
        let depth_fail = self.builder.create_block();
        let check_stack = self.builder.create_block();
        self.builder.set_cold_block(depth_fail);
        self.builder
            .ins()
            .brif(no_depth, depth_fail, &[], check_stack, &[]);

        self.builder.switch_to_block(depth_fail);
        self.unwind_start(pc, rem_before, &readable, UnwindKind::DepthOrDispatch);

        self.builder.switch_to_block(check_stack);
        let no_stack =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::SignedLessThan, self.stack_left, callee_bytes);
        let stack_fail = self.builder.create_block();
        let do_call = self.builder.create_block();
        self.builder.set_cold_block(stack_fail);
        self.builder
            .ins()
            .brif(no_stack, stack_fail, &[], do_call, &[]);

        self.builder.switch_to_block(stack_fail);
        self.unwind_start(pc, rem_before, &readable, UnwindKind::StackLimit);

        self.builder.switch_to_block(do_call);
        let rem_after_call = self.builder.ins().iadd_imm_s(rem_before, -1);
        let next_depth = self.builder.ins().iadd_imm_s(self.depth_left, -1);
        let next_stack = self
            .builder
            .ins()
            .iadd_imm_s(self.stack_left, -callee_bytes);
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
        let fn_v = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(self.function));
        let pc_v = self.builder.ins().iconst(types::I32, i64::from(pc));
        let dst_v = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(inst.operands[0]));
        let res_v = self.builder.ins().iconst(types::I32, i64::from(inst.next));
        let bytes_v = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(self.frame_bytes));
        let caller_sig = self.helper_signature(
            &[types::I32, types::I32, types::I32, types::I32, types::I32],
            &[],
        );
        self.helper(
            abi::UNWIND_CALLER,
            caller_sig,
            &[fn_v, pc_v, dst_v, res_v, bytes_v],
        );
        self.spill_unwind_regs(&readable);
        let zero = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().return_(&[new_budget, zero]);

        self.builder.switch_to_block(cont);
        self.define_from_bits(inst.operands[0], ret_bits)?;
        self.builder.def_var(self.budget, new_budget);
        let next = self.block(inst.next)?;
        self.builder.ins().jump(next, &[]);
        Ok(())
    }

    fn guard_credit(&mut self, pc: u32, budget: Value, required: i64, readable: &[usize]) {
        let insufficient = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, budget, required);
        let paused = self.builder.create_block();
        let run = self.builder.create_block();
        self.builder.set_cold_block(paused);
        self.builder.ins().brif(insufficient, paused, &[], run, &[]);
        self.builder.switch_to_block(paused);
        self.unwind_start(pc, budget, readable, UnwindKind::Interpret);
        self.builder.switch_to_block(run);
    }

    fn unwind_start(&mut self, pc: u32, budget: Value, readable: &[usize], kind: UnwindKind) {
        let fn_v = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(self.function));
        let pc_v = self.builder.ins().iconst(types::I32, i64::from(pc));
        let bytes_v = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(self.frame_bytes));
        let kind_v = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(kind as u32));
        let sig = self.helper_signature(
            &[types::I32, types::I32, types::I64, types::I32, types::I32],
            &[],
        );
        self.helper(
            abi::UNWIND_START,
            sig,
            &[fn_v, pc_v, budget, bytes_v, kind_v],
        );
        self.spill_unwind_regs(readable);
        let neg = self.builder.ins().iconst(types::I64, -1);
        let zero = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().return_(&[neg, zero]);
    }

    fn spill_unwind_regs(&mut self, readable: &[usize]) {
        let sig = self.helper_signature(&[types::I32, types::I64], &[]);
        for &r in readable {
            let reg = self.builder.ins().iconst(types::I32, r as i64);
            let bits = if let Some(var) = self.regs[r] {
                let val = self.builder.use_var(var);
                match self.builder.func.dfg.value_type(val) {
                    types::I8 | types::I32 => self.builder.ins().uextend(types::I64, val),
                    types::F64 => self
                        .builder
                        .ins()
                        .bitcast(types::I64, MemFlagsData::new(), val),
                    _ => val,
                }
            } else {
                self.builder.ins().iconst(types::I64, 0)
            };
            self.helper(abi::UNWIND_REG, sig, &[reg, bits]);
        }
    }

    fn use_reg_bits(&mut self, register: u32) -> Result<Value, LoadError> {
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

    fn define_from_bits(&mut self, register: u32, bits: Value) -> Result<(), LoadError> {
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

    fn block(&self, pc: u32) -> Result<Block, LoadError> {
        self.blocks
            .get(&pc)
            .copied()
            .ok_or_else(|| safepoint::invalid(pc))
    }

    fn helper_signature(&mut self, params: &[Type], returns: &[Type]) -> SigRef {
        let mut signature = Signature::new(self.builder.func.signature.call_conv);
        signature.params.push(AbiParam::new(self.pointer));
        signature
            .params
            .extend(params.iter().copied().map(AbiParam::new));
        signature
            .returns
            .extend(returns.iter().copied().map(AbiParam::new));
        self.builder.import_signature(signature)
    }

    fn helper(&mut self, offset: i32, sig: SigRef, args: &[Value]) -> Inst {
        let addr =
            self.builder
                .ins()
                .load(self.pointer, MemFlagsData::trusted(), self.table, offset);
        let mut arguments = Vec::with_capacity(1 + args.len());
        arguments.push(self.ctx);
        arguments.extend_from_slice(args);
        self.builder.ins().call_indirect(sig, addr, &arguments)
    }
}
