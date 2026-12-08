#![forbid(unsafe_code)]

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{Inst, InstBuilder, SigRef, Type, Value, types};
use cranelift_frontend::FunctionBuilder;
use mo_bytecode::LoadError;
use mo_def::Opcode;
use mo_def::limits::{MO_TIME_MAX_US, MO_TIME_MIN_US};

use crate::abi::{REM_FLOAT, Trap};
use crate::safepoint::{Instruction, Scalar};

pub(crate) trait NumberHost<'a> {
    fn builder_mut(&mut self) -> &mut FunctionBuilder<'a>;
    fn scalar_kind(&self, register: u32) -> Result<Option<Scalar>, LoadError>;
    fn use_reg(&mut self, register: u32) -> Result<Value, LoadError>;
    fn define(&mut self, register: u32, value: Value) -> Result<(), LoadError>;
    fn helper_signature(&mut self, params: &[Type], returns: &[Type]) -> SigRef;
    fn helper(&mut self, offset: i32, sig: SigRef, args: &[Value]) -> Inst;
    fn guard_trap(&mut self, test: Value, pc: u32, budget: Value, readable: &[usize], trap: Trap);
}

struct Safepoint<'a> {
    pc: u32,
    budget: Value,
    readable: &'a [usize],
}

pub(crate) fn lower_number<'a, H: NumberHost<'a>>(
    host: &mut H,
    inst: &Instruction<'_>,
    pc: u32,
    budget: Value,
    readable: &[usize],
) -> Result<bool, LoadError> {
    use Opcode::*;
    let op = inst.opcode;
    let a = inst.operands;
    let point = Safepoint {
        pc,
        budget,
        readable,
    };
    let value = match op {
        NegInt | NegDuration => {
            let value = host.use_reg(a[1])?;
            let zero = host.builder_mut().ins().iconst(types::I64, 0);
            checked(host, op, zero, value, &point)
        }
        NegFloat => {
            let value = host.use_reg(a[1])?;
            host.builder_mut().ins().fneg(value)
        }
        Not => {
            let value = host.use_reg(a[1])?;
            host.builder_mut().ins().bxor_imm_u(value, 1)
        }
        AddInt | SubInt | MulInt | DivInt | RemInt | AddDuration | SubDuration | ScaleDuration
        | AddTime | SubTime | DiffTime => {
            let x = host.use_reg(a[1])?;
            let y = host.use_reg(a[2])?;
            checked(host, op, x, y, &point)
        }
        AddFloat | SubFloat | MulFloat | DivFloat | RemFloat | EqFloat | LtFloat | LeFloat
        | CmpFloat => {
            let x = host.use_reg(a[1])?;
            let y = host.use_reg(a[2])?;
            float(host, op, x, y)
        }
        EqInt | EqBool | EqByte | EqChar | EqTime | EqDuration | EqChoice | LtInt | LtBool
        | LtByte | LtChar | LtTime | LtDuration | LtChoice | LeInt | LeBool | LeByte | LeChar
        | LeTime | LeDuration | LeChoice => {
            if host.scalar_kind(a[1])?.is_none() {
                return Ok(false);
            }
            let x = host.use_reg(a[1])?;
            let y = host.use_reg(a[2])?;
            host.builder_mut().ins().icmp(relation(op), x, y)
        }
        _ => return Ok(false),
    };
    host.define(a[0], value)?;
    Ok(true)
}

fn checked<'a, H: NumberHost<'a>>(
    host: &mut H,
    op: Opcode,
    x: Value,
    y: Value,
    point: &Safepoint<'_>,
) -> Value {
    use Opcode::*;
    let (value, overflow) = match op {
        AddInt | AddDuration | AddTime => host.builder_mut().ins().sadd_overflow(x, y),
        SubInt | NegInt | SubDuration | NegDuration | SubTime | DiffTime => {
            host.builder_mut().ins().ssub_overflow(x, y)
        }
        MulInt | ScaleDuration => host.builder_mut().ins().smul_overflow(x, y),
        DivInt | RemInt => return divide(host, op, x, y, point),
        _ => unreachable!("non-arithmetic opcode {op:?}"),
    };
    let reason = match op {
        AddInt | SubInt | MulInt | NegInt => Trap::IntOverflow,
        AddDuration | SubDuration | ScaleDuration | NegDuration | DiffTime => {
            Trap::DurationOverflow
        }
        AddTime | SubTime => Trap::TimeBounds,
        _ => unreachable!("non-arithmetic opcode {op:?}"),
    };
    let overflow = if reason == Trap::TimeBounds {
        let min = host
            .builder_mut()
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, value, MO_TIME_MIN_US);
        let max =
            host.builder_mut()
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThan, value, MO_TIME_MAX_US);
        let bounds = host.builder_mut().ins().bor(min, max);
        host.builder_mut().ins().bor(overflow, bounds)
    } else {
        overflow
    };
    host.guard_trap(overflow, point.pc, point.budget, point.readable, reason);
    value
}

fn divide<'a, H: NumberHost<'a>>(
    host: &mut H,
    op: Opcode,
    x: Value,
    y: Value,
    point: &Safepoint<'_>,
) -> Value {
    let zero = host.builder_mut().ins().icmp_imm_s(IntCC::Equal, y, 0);
    host.guard_trap(
        zero,
        point.pc,
        point.budget,
        point.readable,
        Trap::DivisionByZero,
    );
    let min = host
        .builder_mut()
        .ins()
        .icmp_imm_s(IntCC::Equal, x, i64::MIN);
    let neg_one = host.builder_mut().ins().icmp_imm_s(IntCC::Equal, y, -1);
    let overflow = host.builder_mut().ins().band(min, neg_one);
    if op == Opcode::RemInt {
        let one = host.builder_mut().ins().iconst(types::I64, 1);
        let divisor = host.builder_mut().ins().select(overflow, one, y);
        host.builder_mut().ins().srem(x, divisor)
    } else {
        host.guard_trap(
            overflow,
            point.pc,
            point.budget,
            point.readable,
            Trap::IntOverflow,
        );
        host.builder_mut().ins().sdiv(x, y)
    }
}

fn float<'a, H: NumberHost<'a>>(host: &mut H, op: Opcode, x: Value, y: Value) -> Value {
    use Opcode::*;
    match op {
        AddFloat => host.builder_mut().ins().fadd(x, y),
        SubFloat => host.builder_mut().ins().fsub(x, y),
        MulFloat => host.builder_mut().ins().fmul(x, y),
        DivFloat => host.builder_mut().ins().fdiv(x, y),
        RemFloat => {
            let sig = host.helper_signature(&[types::F64, types::F64], &[types::F64]);
            let call = host.helper(REM_FLOAT, sig, &[x, y]);
            host.builder_mut().inst_results(call)[0]
        }
        EqFloat => host.builder_mut().ins().fcmp(FloatCC::Equal, x, y),
        LtFloat => host.builder_mut().ins().fcmp(FloatCC::LessThan, x, y),
        LeFloat => host
            .builder_mut()
            .ins()
            .fcmp(FloatCC::LessThanOrEqual, x, y),
        CmpFloat => compare_float(host, x, y),
        _ => unreachable!("non-float opcode {op:?}"),
    }
}

fn compare_float<'a, H: NumberHost<'a>>(host: &mut H, x: Value, y: Value) -> Value {
    let ins = host.builder_mut();
    let x_nan = ins.ins().fcmp(FloatCC::Unordered, x, x);
    let y_nan = ins.ins().fcmp(FloatCC::Unordered, y, y);
    let greater = ins.ins().fcmp(FloatCC::GreaterThan, x, y);
    let less = ins.ins().fcmp(FloatCC::LessThan, x, y);
    let smaller = ins.ins().bor(less, y_nan);
    let gt = ins.ins().iconst(types::I32, 2);
    let eq = ins.ins().iconst(types::I32, 1);
    let lt = ins.ins().iconst(types::I32, 0);
    let ordered = ins.ins().select(greater, gt, eq);
    let ordered = ins.ins().select(smaller, lt, ordered);
    let unordered = ins.ins().select(y_nan, eq, gt);
    ins.ins().select(x_nan, unordered, ordered)
}

fn relation(op: Opcode) -> IntCC {
    use Opcode::*;
    match op {
        EqInt | EqBool | EqByte | EqChar | EqTime | EqDuration | EqChoice => IntCC::Equal,
        LtInt | LtTime | LtDuration => IntCC::SignedLessThan,
        LeInt | LeTime | LeDuration => IntCC::SignedLessThanOrEqual,
        LtBool | LtByte | LtChar | LtChoice => IntCC::UnsignedLessThan,
        LeBool | LeByte | LeChar | LeChoice => IntCC::UnsignedLessThanOrEqual,
        _ => unreachable!("non-integer comparison {op:?}"),
    }
}
