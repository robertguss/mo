use mo_def::Opcode;
use mo_def::limits::{MO_TIME_MAX_US, MO_TIME_MIN_US};
use mo_heap::decimal::{decimal_add, decimal_div, decimal_mul, decimal_rem, decimal_sub};
use mo_heap::{Heap, InlinePayload, Value};

pub(crate) enum NumberError {
    Invalid(&'static str),
    OutOfMemory,
}

pub(crate) fn eval_number(
    heap: &Heap,
    op: Opcode,
    a: &Value,
    b: Option<&Value>,
) -> Result<Value, NumberError> {
    match op {
        Opcode::NegInt => {
            return a
                .as_int()
                .checked_neg()
                .map(Value::Int)
                .ok_or(NumberError::Invalid("overflow: Int"));
        }
        Opcode::NegDecimal => {
            return heap
                .decimal(-a.as_decimal())
                .map_err(|_| NumberError::OutOfMemory);
        }
        Opcode::NegFloat => return Ok(Value::Float(-a.as_float())),
        Opcode::NegDuration => {
            return a
                .as_duration()
                .checked_neg()
                .map(Value::Duration)
                .ok_or(NumberError::Invalid("overflow: Duration"));
        }
        Opcode::Not => return Ok(Value::Bool(!a.as_bool())),
        Opcode::RangeStart => return Ok(Value::Int(a.as_range().0)),
        Opcode::RangeEnd => return Ok(Value::Int(a.as_range().1)),
        _ => {}
    }

    let b = b.ok_or(NumberError::Invalid(
        "internal error: missing binary operand",
    ))?;
    match op {
        Opcode::AddInt => a
            .as_int()
            .checked_add(b.as_int())
            .map(Value::Int)
            .ok_or(NumberError::Invalid("overflow: Int")),
        Opcode::SubInt => a
            .as_int()
            .checked_sub(b.as_int())
            .map(Value::Int)
            .ok_or(NumberError::Invalid("overflow: Int")),
        Opcode::MulInt => a
            .as_int()
            .checked_mul(b.as_int())
            .map(Value::Int)
            .ok_or(NumberError::Invalid("overflow: Int")),
        Opcode::DivInt => {
            let x = a.as_int();
            let y = b.as_int();
            if y == 0 {
                return Err(NumberError::Invalid("dividing by zero"));
            }
            x.checked_div(y)
                .map(Value::Int)
                .ok_or(NumberError::Invalid("overflow: Int"))
        }
        Opcode::RemInt => {
            let x = a.as_int();
            let y = b.as_int();
            if y == 0 {
                return Err(NumberError::Invalid("dividing by zero"));
            }
            if x == i64::MIN && y == -1 {
                return Ok(Value::Int(0));
            }
            Ok(Value::Int(x % y))
        }

        Opcode::AddDecimal => decimal_add(a.as_decimal(), b.as_decimal())
            .ok_or(NumberError::Invalid("overflow: Decimal"))
            .and_then(|value| heap.decimal(value).map_err(|_| NumberError::OutOfMemory)),
        Opcode::SubDecimal => decimal_sub(a.as_decimal(), b.as_decimal())
            .ok_or(NumberError::Invalid("overflow: Decimal"))
            .and_then(|value| heap.decimal(value).map_err(|_| NumberError::OutOfMemory)),
        Opcode::MulDecimal => decimal_mul(a.as_decimal(), b.as_decimal())
            .ok_or(NumberError::Invalid("overflow: Decimal"))
            .and_then(|value| heap.decimal(value).map_err(|_| NumberError::OutOfMemory)),
        Opcode::DivDecimal => {
            let y = b.as_decimal();
            if y == 0 {
                return Err(NumberError::Invalid("dividing by zero"));
            }
            decimal_div(a.as_decimal(), y)
                .ok_or(NumberError::Invalid("overflow: Decimal"))
                .and_then(|value| heap.decimal(value).map_err(|_| NumberError::OutOfMemory))
        }
        Opcode::RemDecimal => {
            let y = b.as_decimal();
            if y == 0 {
                return Err(NumberError::Invalid("dividing by zero"));
            }
            heap.decimal(decimal_rem(a.as_decimal(), y))
                .map_err(|_| NumberError::OutOfMemory)
        }

        Opcode::AddFloat => Ok(Value::Float(a.as_float() + b.as_float())),
        Opcode::SubFloat => Ok(Value::Float(a.as_float() - b.as_float())),
        Opcode::MulFloat => Ok(Value::Float(a.as_float() * b.as_float())),
        Opcode::DivFloat => Ok(Value::Float(a.as_float() / b.as_float())),
        Opcode::RemFloat => Ok(Value::Float(a.as_float() % b.as_float())),

        Opcode::AddDuration => a
            .as_duration()
            .checked_add(b.as_duration())
            .map(Value::Duration)
            .ok_or(NumberError::Invalid("overflow: Duration")),
        Opcode::SubDuration => a
            .as_duration()
            .checked_sub(b.as_duration())
            .map(Value::Duration)
            .ok_or(NumberError::Invalid("overflow: Duration")),
        Opcode::ScaleDuration => a
            .as_duration()
            .checked_mul(b.as_int())
            .map(Value::Duration)
            .ok_or(NumberError::Invalid("overflow: Duration")),
        Opcode::AddTime => {
            let sum = i128::from(a.as_time()) + i128::from(b.as_duration());
            if sum < i128::from(MO_TIME_MIN_US) || sum > i128::from(MO_TIME_MAX_US) {
                return Err(NumberError::Invalid("time outside years 1 to 9999"));
            }
            Ok(Value::Time(sum as i64))
        }
        Opcode::SubTime => {
            let diff = i128::from(a.as_time()) - i128::from(b.as_duration());
            if diff < i128::from(MO_TIME_MIN_US) || diff > i128::from(MO_TIME_MAX_US) {
                return Err(NumberError::Invalid("time outside years 1 to 9999"));
            }
            Ok(Value::Time(diff as i64))
        }
        Opcode::DiffTime => {
            let diff = i128::from(a.as_time()) - i128::from(b.as_time());
            i64::try_from(diff)
                .map(Value::Duration)
                .map_err(|_| NumberError::Invalid("overflow: Duration"))
        }

        Opcode::EqInt => Ok(Value::Bool(a.as_int() == b.as_int())),
        Opcode::EqDecimal => Ok(Value::Bool(a.as_decimal() == b.as_decimal())),
        Opcode::EqFloat => Ok(Value::Bool(a.as_float() == b.as_float())),
        Opcode::EqBool => Ok(Value::Bool(a.as_bool() == b.as_bool())),
        Opcode::EqByte => Ok(Value::Bool(a.as_byte() == b.as_byte())),
        Opcode::EqChar => Ok(Value::Bool(a.as_char() == b.as_char())),
        Opcode::EqTime => Ok(Value::Bool(a.as_time() == b.as_time())),
        Opcode::EqDuration => Ok(Value::Bool(a.as_duration() == b.as_duration())),
        Opcode::EqChoice => Ok(Value::Bool(a.as_tag() == b.as_tag())),

        Opcode::LtInt => Ok(Value::Bool(a.as_int() < b.as_int())),
        Opcode::LtDecimal => Ok(Value::Bool(a.as_decimal() < b.as_decimal())),
        Opcode::LtFloat => Ok(Value::Bool(a.as_float() < b.as_float())),
        Opcode::LtBool => Ok(Value::Bool(!a.as_bool() & b.as_bool())),
        Opcode::LtByte => Ok(Value::Bool(a.as_byte() < b.as_byte())),
        Opcode::LtChar => Ok(Value::Bool(a.as_char() < b.as_char())),
        Opcode::LtTime => Ok(Value::Bool(a.as_time() < b.as_time())),
        Opcode::LtDuration => Ok(Value::Bool(a.as_duration() < b.as_duration())),
        Opcode::LtChoice => Ok(Value::Bool(a.as_tag() < b.as_tag())),

        Opcode::LeInt => Ok(Value::Bool(a.as_int() <= b.as_int())),
        Opcode::LeDecimal => Ok(Value::Bool(a.as_decimal() <= b.as_decimal())),
        Opcode::LeFloat => Ok(Value::Bool(a.as_float() <= b.as_float())),
        Opcode::LeBool => Ok(Value::Bool(a.as_bool() <= b.as_bool())),
        Opcode::LeByte => Ok(Value::Bool(a.as_byte() <= b.as_byte())),
        Opcode::LeChar => Ok(Value::Bool(a.as_char() <= b.as_char())),
        Opcode::LeTime => Ok(Value::Bool(a.as_time() <= b.as_time())),
        Opcode::LeDuration => Ok(Value::Bool(a.as_duration() <= b.as_duration())),
        Opcode::LeChoice => Ok(Value::Bool(a.as_tag() <= b.as_tag())),

        Opcode::CmpFloat => {
            let x = a.as_float();
            let y = b.as_float();
            let tag = if x.is_nan() {
                if y.is_nan() { 1 } else { 2 }
            } else if y.is_nan() || x < y {
                0
            } else if x > y {
                2
            } else {
                1
            };
            Ok(Value::inline_choice(tag, InlinePayload::Empty))
        }

        Opcode::MakeRange => heap
            .range(a.as_int(), b.as_int())
            .map_err(|_| NumberError::OutOfMemory),

        _ => unreachable!("non-numeric opcode {op:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_invalid(res: Result<Value, NumberError>, expected: &str) {
        assert!(
            matches!(res, Err(NumberError::Invalid(msg)) if msg == expected),
            "expected Invalid({expected})"
        );
    }

    #[test]
    fn checked_int_decimal_float_time_duration_and_comparisons() {
        let heap = Heap::new(1024 * 1024);

        assert_invalid(
            eval_number(&heap, Opcode::NegInt, &Value::Int(i64::MIN), None),
            "overflow: Int",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::AddInt,
                &Value::Int(i64::MAX),
                Some(&Value::Int(1)),
            ),
            "overflow: Int",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::SubInt,
                &Value::Int(i64::MIN),
                Some(&Value::Int(1)),
            ),
            "overflow: Int",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::MulInt,
                &Value::Int(i64::MAX),
                Some(&Value::Int(2)),
            ),
            "overflow: Int",
        );
        assert_invalid(
            eval_number(&heap, Opcode::DivInt, &Value::Int(10), Some(&Value::Int(0))),
            "dividing by zero",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::DivInt,
                &Value::Int(i64::MIN),
                Some(&Value::Int(-1)),
            ),
            "overflow: Int",
        );
        assert_invalid(
            eval_number(&heap, Opcode::RemInt, &Value::Int(10), Some(&Value::Int(0))),
            "dividing by zero",
        );
        assert_eq!(
            eval_number(
                &heap,
                Opcode::RemInt,
                &Value::Int(i64::MIN),
                Some(&Value::Int(-1))
            )
            .ok()
            .map(|v| v.as_int()),
            Some(0)
        );
        assert_eq!(
            eval_number(&heap, Opcode::RemInt, &Value::Int(7), Some(&Value::Int(3)))
                .ok()
                .map(|v| v.as_int()),
            Some(1)
        );

        let d_zero = heap.decimal(0).expect("zero");
        let d_two = heap.decimal(2_000_000_000_000_000_000).expect("two");
        let d_five = heap.decimal(5_000_000_000_000_000_000).expect("five");
        assert!(eval_number(&heap, Opcode::NegDecimal, &d_two, None).is_ok());
        assert!(eval_number(&heap, Opcode::AddDecimal, &d_two, Some(&d_five)).is_ok());
        assert!(eval_number(&heap, Opcode::SubDecimal, &d_five, Some(&d_two)).is_ok());
        assert!(eval_number(&heap, Opcode::MulDecimal, &d_two, Some(&d_five)).is_ok());
        assert!(eval_number(&heap, Opcode::DivDecimal, &d_five, Some(&d_two)).is_ok());
        assert!(eval_number(&heap, Opcode::RemDecimal, &d_five, Some(&d_two)).is_ok());
        assert_invalid(
            eval_number(&heap, Opcode::DivDecimal, &d_five, Some(&d_zero)),
            "dividing by zero",
        );
        assert_invalid(
            eval_number(&heap, Opcode::RemDecimal, &d_five, Some(&d_zero)),
            "dividing by zero",
        );

        assert!(eval_number(&heap, Opcode::NegFloat, &Value::Float(1.5), None).is_ok());
        for op in [
            Opcode::AddFloat,
            Opcode::SubFloat,
            Opcode::MulFloat,
            Opcode::DivFloat,
            Opcode::RemFloat,
        ] {
            assert!(eval_number(&heap, op, &Value::Float(5.0), Some(&Value::Float(2.0))).is_ok());
        }
        assert_eq!(
            eval_number(
                &heap,
                Opcode::CmpFloat,
                &Value::Float(f64::NAN),
                Some(&Value::Float(f64::NAN))
            )
            .ok()
            .map(|v| v.as_tag()),
            Some(1)
        );
        assert_eq!(
            eval_number(
                &heap,
                Opcode::CmpFloat,
                &Value::Float(f64::NAN),
                Some(&Value::Float(1.0))
            )
            .ok()
            .map(|v| v.as_tag()),
            Some(2)
        );
        assert_eq!(
            eval_number(
                &heap,
                Opcode::CmpFloat,
                &Value::Float(1.0),
                Some(&Value::Float(f64::NAN))
            )
            .ok()
            .map(|v| v.as_tag()),
            Some(0)
        );
        assert_eq!(
            eval_number(
                &heap,
                Opcode::CmpFloat,
                &Value::Float(2.0),
                Some(&Value::Float(1.0))
            )
            .ok()
            .map(|v| v.as_tag()),
            Some(2)
        );
        assert_eq!(
            eval_number(
                &heap,
                Opcode::CmpFloat,
                &Value::Float(1.0),
                Some(&Value::Float(1.0))
            )
            .ok()
            .map(|v| v.as_tag()),
            Some(1)
        );

        assert_invalid(
            eval_number(&heap, Opcode::NegDuration, &Value::Duration(i64::MIN), None),
            "overflow: Duration",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::AddDuration,
                &Value::Duration(i64::MAX),
                Some(&Value::Duration(1)),
            ),
            "overflow: Duration",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::SubDuration,
                &Value::Duration(i64::MIN),
                Some(&Value::Duration(1)),
            ),
            "overflow: Duration",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::ScaleDuration,
                &Value::Duration(i64::MAX),
                Some(&Value::Int(2)),
            ),
            "overflow: Duration",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::AddTime,
                &Value::Time(MO_TIME_MAX_US),
                Some(&Value::Duration(1)),
            ),
            "time outside years 1 to 9999",
        );
        assert_invalid(
            eval_number(
                &heap,
                Opcode::SubTime,
                &Value::Time(MO_TIME_MIN_US),
                Some(&Value::Duration(1)),
            ),
            "time outside years 1 to 9999",
        );
        assert!(
            eval_number(
                &heap,
                Opcode::AddTime,
                &Value::Time(0),
                Some(&Value::Duration(5))
            )
            .is_ok()
        );
        assert!(
            eval_number(
                &heap,
                Opcode::SubTime,
                &Value::Time(5),
                Some(&Value::Duration(5))
            )
            .is_ok()
        );
        assert!(
            eval_number(
                &heap,
                Opcode::DiffTime,
                &Value::Time(10),
                Some(&Value::Time(3))
            )
            .is_ok()
        );

        let range = eval_number(
            &heap,
            Opcode::MakeRange,
            &Value::Int(1),
            Some(&Value::Int(5)),
        )
        .ok()
        .expect("range");
        assert_eq!(
            eval_number(&heap, Opcode::RangeStart, &range, None)
                .ok()
                .map(|v| v.as_int()),
            Some(1)
        );
        assert_eq!(
            eval_number(&heap, Opcode::RangeEnd, &range, None)
                .ok()
                .map(|v| v.as_int()),
            Some(5)
        );
        assert_eq!(
            eval_number(&heap, Opcode::Not, &Value::Bool(false), None)
                .ok()
                .map(|v| v.as_bool()),
            Some(true)
        );

        let c0 = Value::inline_choice(0, InlinePayload::Empty);
        let c1 = Value::inline_choice(1, InlinePayload::Empty);
        for (op, lhs, rhs) in [
            (Opcode::EqInt, Value::Int(1), Value::Int(1)),
            (Opcode::EqDecimal, d_two.clone(), d_two.clone()),
            (Opcode::EqFloat, Value::Float(1.0), Value::Float(1.0)),
            (Opcode::EqBool, Value::Bool(true), Value::Bool(true)),
            (Opcode::EqByte, Value::Byte(1), Value::Byte(1)),
            (Opcode::EqChar, Value::Char('a'), Value::Char('a')),
            (Opcode::EqTime, Value::Time(1), Value::Time(1)),
            (Opcode::EqDuration, Value::Duration(1), Value::Duration(1)),
            (Opcode::EqChoice, c0.clone(), c0.clone()),
            (Opcode::LtInt, Value::Int(1), Value::Int(2)),
            (Opcode::LtDecimal, d_two.clone(), d_five.clone()),
            (Opcode::LtFloat, Value::Float(1.0), Value::Float(2.0)),
            (Opcode::LtBool, Value::Bool(false), Value::Bool(true)),
            (Opcode::LtByte, Value::Byte(1), Value::Byte(2)),
            (Opcode::LtChar, Value::Char('a'), Value::Char('b')),
            (Opcode::LtTime, Value::Time(1), Value::Time(2)),
            (Opcode::LtDuration, Value::Duration(1), Value::Duration(2)),
            (Opcode::LtChoice, c0.clone(), c1.clone()),
            (Opcode::LeInt, Value::Int(1), Value::Int(1)),
            (Opcode::LeDecimal, d_two, d_five),
            (Opcode::LeFloat, Value::Float(1.0), Value::Float(1.0)),
            (Opcode::LeBool, Value::Bool(false), Value::Bool(true)),
            (Opcode::LeByte, Value::Byte(1), Value::Byte(1)),
            (Opcode::LeChar, Value::Char('a'), Value::Char('a')),
            (Opcode::LeTime, Value::Time(1), Value::Time(1)),
            (Opcode::LeDuration, Value::Duration(1), Value::Duration(1)),
            (Opcode::LeChoice, c0, c1),
        ] {
            assert_eq!(
                eval_number(&heap, op, &lhs, Some(&rhs))
                    .ok()
                    .map(|v| v.as_bool()),
                Some(true)
            );
        }

        assert_invalid(
            eval_number(&heap, Opcode::AddInt, &Value::Int(1), None),
            "internal error: missing binary operand",
        );
    }
}
