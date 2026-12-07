#![forbid(unsafe_code)]

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{InstBuilder, Value, types};
use mo_bytecode::LoadError;
use mo_def::Opcode;
use mo_def::limits::{MO_TIME_MAX_US, MO_TIME_MIN_US};

use crate::abi::{REM_FLOAT, Trap};
use crate::lower::Lower;
use crate::safepoint::Instruction;

struct Safepoint<'a> {
    pc: Value,
    budget: Value,
    readable: &'a [usize],
}

impl Lower<'_, '_> {
    pub(crate) fn number(
        &mut self,
        inst: &Instruction<'_>,
        pc: Value,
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
                let value = self.use_reg(a[1])?;
                let zero = self.builder.ins().iconst(types::I64, 0);
                self.checked(op, zero, value, &point)
            }
            NegFloat => {
                let value = self.use_reg(a[1])?;
                self.builder.ins().fneg(value)
            }
            Not => {
                let value = self.use_reg(a[1])?;
                self.builder.ins().bxor_imm_u(value, 1)
            }
            AddInt | SubInt | MulInt | DivInt | RemInt | AddDuration | SubDuration
            | ScaleDuration | AddTime | SubTime | DiffTime => {
                let x = self.use_reg(a[1])?;
                let y = self.use_reg(a[2])?;
                self.checked(op, x, y, &point)
            }
            AddFloat | SubFloat | MulFloat | DivFloat | RemFloat | EqFloat | LtFloat | LeFloat
            | CmpFloat => {
                let x = self.use_reg(a[1])?;
                let y = self.use_reg(a[2])?;
                self.float(op, x, y)
            }
            EqInt | EqBool | EqByte | EqChar | EqTime | EqDuration | EqChoice | LtInt | LtBool
            | LtByte | LtChar | LtTime | LtDuration | LtChoice | LeInt | LeBool | LeByte
            | LeChar | LeTime | LeDuration | LeChoice => {
                if self.scalar_kind(a[1])?.is_none() {
                    return Ok(false);
                }
                let x = self.use_reg(a[1])?;
                let y = self.use_reg(a[2])?;
                self.builder.ins().icmp(relation(op), x, y)
            }
            _ => return Ok(false),
        };
        self.define(a[0], value)?;
        Ok(true)
    }

    fn checked(&mut self, op: Opcode, x: Value, y: Value, point: &Safepoint<'_>) -> Value {
        use Opcode::*;
        let (value, overflow) = match op {
            AddInt | AddDuration | AddTime => self.builder.ins().sadd_overflow(x, y),
            SubInt | NegInt | SubDuration | NegDuration | SubTime | DiffTime => {
                self.builder.ins().ssub_overflow(x, y)
            }
            MulInt | ScaleDuration => self.builder.ins().smul_overflow(x, y),
            DivInt | RemInt => return self.divide(op, x, y, point),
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
            let min = self
                .builder
                .ins()
                .icmp_imm_s(IntCC::SignedLessThan, value, MO_TIME_MIN_US);
            let max =
                self.builder
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThan, value, MO_TIME_MAX_US);
            let bounds = self.builder.ins().bor(min, max);
            self.builder.ins().bor(overflow, bounds)
        } else {
            overflow
        };
        self.guard(overflow, point.pc, point.budget, point.readable, reason);
        value
    }

    fn divide(&mut self, op: Opcode, x: Value, y: Value, point: &Safepoint<'_>) -> Value {
        let zero = self.builder.ins().icmp_imm_s(IntCC::Equal, y, 0);
        self.guard(
            zero,
            point.pc,
            point.budget,
            point.readable,
            Trap::DivisionByZero,
        );
        let min = self.builder.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
        let neg_one = self.builder.ins().icmp_imm_s(IntCC::Equal, y, -1);
        let overflow = self.builder.ins().band(min, neg_one);
        if op == Opcode::RemInt {
            let one = self.builder.ins().iconst(types::I64, 1);
            let divisor = self.builder.ins().select(overflow, one, y);
            self.builder.ins().srem(x, divisor)
        } else {
            self.guard(
                overflow,
                point.pc,
                point.budget,
                point.readable,
                Trap::IntOverflow,
            );
            self.builder.ins().sdiv(x, y)
        }
    }

    fn float(&mut self, op: Opcode, x: Value, y: Value) -> Value {
        use Opcode::*;
        match op {
            AddFloat => self.builder.ins().fadd(x, y),
            SubFloat => self.builder.ins().fsub(x, y),
            MulFloat => self.builder.ins().fmul(x, y),
            DivFloat => self.builder.ins().fdiv(x, y),
            RemFloat => {
                let sig = self.helper_signature(&[types::F64, types::F64], &[types::F64]);
                let call = self.helper(REM_FLOAT, sig, &[x, y]);
                self.builder.inst_results(call)[0]
            }
            EqFloat => self.builder.ins().fcmp(FloatCC::Equal, x, y),
            LtFloat => self.builder.ins().fcmp(FloatCC::LessThan, x, y),
            LeFloat => self.builder.ins().fcmp(FloatCC::LessThanOrEqual, x, y),
            CmpFloat => self.compare_float(x, y),
            _ => unreachable!("non-float opcode {op:?}"),
        }
    }

    fn compare_float(&mut self, x: Value, y: Value) -> Value {
        let x_nan = self.builder.ins().fcmp(FloatCC::Unordered, x, x);
        let y_nan = self.builder.ins().fcmp(FloatCC::Unordered, y, y);
        let greater = self.builder.ins().fcmp(FloatCC::GreaterThan, x, y);
        let less = self.builder.ins().fcmp(FloatCC::LessThan, x, y);
        let smaller = self.builder.ins().bor(less, y_nan);
        let gt = self.builder.ins().iconst(types::I32, 2);
        let eq = self.builder.ins().iconst(types::I32, 1);
        let lt = self.builder.ins().iconst(types::I32, 0);
        let ordered = self.builder.ins().select(greater, gt, eq);
        let ordered = self.builder.ins().select(smaller, lt, ordered);
        let unordered = self.builder.ins().select(y_nan, eq, gt);
        self.builder.ins().select(x_nan, unordered, ordered)
    }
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
