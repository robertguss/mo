#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::immediates::Ieee64;
use cranelift_codegen::ir::{
    AbiParam, Block, Function, InstBuilder, MemFlagsData, SigRef, Signature, Type, Value, types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Module};
use mo_bytecode::{BytecodeFile, ConstantValue, FunctionDef, LoadError};
use mo_def::{Opcode, OperandAccess, OperandKind};

use crate::abi::{self, JitExit, Trap};
use crate::safepoint::{self, Instruction, Run, Scalar};

#[derive(Clone, Copy)]
struct Entry {
    dispatch: Block,
    body: Block,
}

pub(crate) struct Lower<'a, 'b> {
    pub(crate) builder: FunctionBuilder<'a>,
    pub(crate) file: &'b BytecodeFile,
    def: &'b FunctionDef,
    function: u32,
    regs: Vec<Option<Variable>>,
    scalars: Vec<Option<Scalar>>,
    entries: BTreeMap<u32, Entry>,
    readable: BTreeMap<u32, Vec<usize>>,
    ctx: Value,
    table: Value,
    pc: Value,
    initial_budget: Value,
    budget: Variable,
    pointer: Type,
    module: &'b mut JITModule,
    ids: &'b [Option<FuncId>],
}

pub(crate) fn function(
    ir: &mut Function,
    file: &BytecodeFile,
    function: u32,
    module: &mut JITModule,
    ids: &[Option<FuncId>],
) -> Result<(), LoadError> {
    let target = module.target_config();
    let pointer = target.pointer_type();
    let def = &file.functions[function as usize];
    let scalars: Vec<_> = def
        .register_types
        .iter()
        .map(|&ty| Scalar::for_type(file, ty))
        .collect();
    let readable = safepoint::readable_scalars(file, function, &scalars)?;
    let runs = safepoint::runs(def, &readable)?;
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
    let entries = readable
        .keys()
        .map(|&pc| {
            (
                pc,
                Entry {
                    dispatch: builder.create_block(),
                    body: builder.create_block(),
                },
            )
        })
        .collect();
    let mut lower = Lower {
        builder,
        file,
        def,
        function,
        regs,
        scalars,
        entries,
        readable,
        ctx,
        table,
        pc,
        initial_budget,
        budget,
        pointer,
        module,
        ids,
    };
    lower.dispatch();
    for (&pc, run) in &runs {
        let regs = lower.readable[&pc].clone();
        lower.instruction(pc, &regs, run)?;
    }
    lower.builder.seal_all_blocks();
    lower.builder.finalize(target);
    Ok(())
}

impl Lower<'_, '_> {
    fn dispatch(&mut self) {
        let invalid = self.builder.create_block();
        let mut switch = Switch::new();
        for (&pc, entry) in &self.entries {
            switch.set_entry(u128::from(pc), entry.dispatch);
        }
        switch.emit(&mut self.builder, self.pc, invalid);
        self.builder.switch_to_block(invalid);
        self.leave(self.pc, self.initial_budget, JitExit::Interpret);
    }

    fn instruction(&mut self, pc: u32, readable: &[usize], run: &Run) -> Result<(), LoadError> {
        let inst = safepoint::instruction(self.def, pc)?;
        let entry = self.entries[&pc];
        self.builder.switch_to_block(entry.dispatch);
        let at = self.builder.ins().iconst(types::I32, i64::from(pc));
        if !run.leader {
            self.guard_credit(at, self.initial_budget, run.cost, None);
        }
        self.reload(readable);
        self.builder.ins().jump(entry.body, &[]);
        self.builder.switch_to_block(entry.body);
        let at = self.builder.ins().iconst(types::I32, i64::from(pc));
        let credit = self.builder.use_var(self.budget);
        if run.leader {
            self.guard_credit(at, credit, run.cost, Some(readable));
        }
        let next_budget = self.builder.ins().iadd_imm_s(credit, -1);
        if self.control(&inst) {
            self.builder.def_var(self.budget, next_budget);
            self.terminator(&inst)?;
        } else if inst.opcode == Opcode::Ret {
            self.spill(readable);
            self.return_from_vm(at, credit);
        } else if inst.opcode == Opcode::Call
            && let Some(id) = self.ids.get(inst.operands[1] as usize).copied().flatten()
        {
            self.spill(readable);
            self.direct_call(id, &inst, at, credit)?;
        } else if self.scalar(&inst, at, next_budget, readable)? {
            self.builder.def_var(self.budget, next_budget);
            self.jump(inst.next)?;
        } else {
            self.runtime_instruction(&inst, pc, at, credit, readable)?;
        }
        Ok(())
    }

    fn runtime_instruction(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        at: Value,
        credit: Value,
        readable: &[usize],
    ) -> Result<(), LoadError> {
        use Opcode::*;
        let self_tail = inst.opcode == TailCall && inst.operands[0] == self.function;
        if matches!(
            inst.opcode,
            Call | CallClosure | TailCallClosure | Stop | Fail
        ) || (inst.opcode == TailCall && !self_tail)
        {
            self.spill(readable);
            self.leave(at, credit, JitExit::Interpret);
            return Ok(());
        }
        if matches!(inst.opcode, Host | Sim) || self_tail {
            self.spill(readable);
        } else {
            self.spill_operands(inst, pc, readable);
        }
        let budget = self.vm_step(at, credit);
        self.builder.def_var(self.budget, budget);
        if self_tail {
            let regs = self.readable[&0].clone();
            self.reload(&regs);
            self.jump(0)
        } else {
            self.reload_written(inst);
            self.jump(inst.next)
        }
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
        self.leave(pc, budget, JitExit::Interpret);
        self.builder.switch_to_block(run);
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

    fn terminator(&mut self, inst: &Instruction<'_>) -> Result<(), LoadError> {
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
                let tag = if self.scalar_kind(a[0])? == Some(Scalar::Bits32) {
                    self.use_reg(a[0])?
                } else {
                    let reg = self.builder.ins().iconst(types::I32, i64::from(a[0]));
                    let sig = self.helper_signature(&[types::I32], &[types::I32]);
                    let call = self.helper(abi::CASE_TAG, sig, &[reg]);
                    self.builder.inst_results(call)[0]
                };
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

    fn scalar(
        &mut self,
        inst: &Instruction<'_>,
        pc: Value,
        budget: Value,
        readable: &[usize],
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
            Opcode::Drop | Opcode::Clear => return Ok(self.scalar_kind(a[0])?.is_some()),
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
        self.number(inst, pc, budget, readable)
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

    fn block(&self, pc: u32) -> Result<Block, LoadError> {
        self.entries
            .get(&pc)
            .map(|e| e.body)
            .ok_or_else(|| safepoint::invalid(pc))
    }

    fn jump(&mut self, pc: u32) -> Result<(), LoadError> {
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

    fn spill(&mut self, readable: &[usize]) {
        let spill = self.helper_signature(&[types::I32, types::I64], &[]);
        for &r in readable {
            let reg = self.builder.ins().iconst(types::I32, r as i64);
            let bits = if let Some(variable) = self.regs[r] {
                let val = self.builder.use_var(variable);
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
            self.helper(abi::SPILL, spill, &[reg, bits]);
        }
    }

    fn leave(&mut self, pc: Value, budget: Value, exit: JitExit) {
        let status = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(exit as u32));
        let sig = self.helper_signature(&[types::I32, types::I64, types::I32], &[]);
        self.helper(abi::LEAVE, sig, &[pc, budget, status]);
        self.builder.ins().return_(&[status]);
    }

    pub(crate) fn guard(
        &mut self,
        test: Value,
        pc: Value,
        budget: Value,
        readable: &[usize],
        trap: Trap,
    ) {
        let fail = self.builder.create_block();
        let pass = self.builder.create_block();
        self.builder.set_cold_block(fail);
        self.builder.ins().brif(test, fail, &[], pass, &[]);
        self.builder.switch_to_block(fail);
        self.spill(readable);
        let reason = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(trap as u32));
        let sig = self.helper_signature(&[types::I32, types::I64, types::I32], &[]);
        self.helper(abi::TRAP, sig, &[pc, budget, reason]);
        let status = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(JitExit::Trap as u32));
        self.builder.ins().return_(&[status]);
        self.builder.switch_to_block(pass);
    }

    pub(crate) fn helper_signature(&mut self, params: &[Type], returns: &[Type]) -> SigRef {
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

    pub(crate) fn helper(
        &mut self,
        offset: i32,
        sig: SigRef,
        args: &[Value],
    ) -> cranelift_codegen::ir::Inst {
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

impl Lower<'_, '_> {
    fn vm_step(&mut self, pc: Value, budget: Value) -> Value {
        let sig = self.helper_signature(&[types::I32, types::I64], &[types::I64]);
        let call = self.helper(abi::STEP, sig, &[pc, budget]);
        let credit = self.builder.inst_results(call)[0];
        let exit = self.builder.create_block();
        let cont = self.builder.create_block();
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

    fn return_from_vm(&mut self, pc: Value, budget: Value) {
        self.vm_step(pc, budget);
        let returned = self
            .builder
            .ins()
            .iconst(types::I32, i64::from(JitExit::Returned as u32));
        self.builder.ins().return_(&[returned]);
    }

    fn direct_call(
        &mut self,
        target: FuncId,
        inst: &Instruction<'_>,
        pc: Value,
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
}
