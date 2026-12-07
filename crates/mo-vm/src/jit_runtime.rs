#![forbid(unsafe_code)]

use std::sync::{Arc, OnceLock};

use mo_bytecode::{BytecodeFile, ErrorKind, TypeKind};
use mo_def::limits::{MO_DEFAULT_STACK_SIZE, MO_LIMIT_NESTING_DEPTH, MO_LIMIT_PROCESS_REDUCTIONS};
use mo_heap::{InlinePayload, Value};
use mo_jit::{CompiledJitImage, JitError, JitExit, JitHelperTable, Trap};

use crate::scheduler::StepOutcome;
use crate::{ControlledOutcome, ExecCtx};

pub(crate) type NativeCode = Arc<OnceLock<Result<Option<CompiledJitImage>, Arc<JitError>>>>;

pub(crate) fn compile(file: &BytecodeFile) -> Result<Option<CompiledJitImage>, Arc<JitError>> {
    match CompiledJitImage::compile(file) {
        Ok(image) => Ok(Some(image)),
        Err(JitError::TooManyFunctions(_) | JitError::CodeBudgetExceeded(_)) => Ok(None),
        Err(JitError::Lowering(e)) if e.kind == ErrorKind::Limit => Ok(None),
        Err(e) => Err(Arc::new(e)),
    }
}

struct State<'s, 'a, 'k, 'f> {
    exec: &'s mut ExecCtx<'a, 'k, 'f>,
    credit: i64,
    native_frame_bytes: usize,
    base_depth: usize,
    outcome: Option<StepOutcome>,
}

impl State<'_, '_, '_, '_> {
    const HELPERS: JitHelperTable<Self> = JitHelperTable {
        load: Self::load,
        spill: Self::spill,
        leave: Self::leave,
        trap: Self::trap,
        step: Self::step,
        credit: Self::credit,
        case_tag: Self::case_tag,
        rem_float: Self::rem_float,
    };

    extern "C" fn load(&mut self, reg: u32) -> u64 {
        let val = self.exec.read_reg(reg as usize);
        match self.kind(reg) {
            TypeKind::Bool => u64::from(val.as_bool()),
            TypeKind::Byte => u64::from(val.as_byte()),
            TypeKind::Char => u64::from(u32::from(val.as_char())),
            TypeKind::Int => val.as_int() as u64,
            TypeKind::Float => val.as_float().to_bits(),
            TypeKind::Time => val.as_time() as u64,
            TypeKind::Duration => val.as_duration() as u64,
            TypeKind::Choice => u64::from(val.as_tag()),
            _ => unreachable!("native load requires a scalar register"),
        }
    }

    extern "C" fn spill(&mut self, reg: u32, bits: u64) {
        let val = match self.kind(reg) {
            TypeKind::Unit => Value::Unit,
            TypeKind::Bool => Value::Bool(bits != 0),
            TypeKind::Byte => Value::Byte(bits as u8),
            TypeKind::Char => {
                #[expect(
                    clippy::expect_used,
                    reason = "verified Char operations preserve Unicode scalars"
                )]
                let ch = char::from_u32(bits as u32).expect("valid native Char");
                Value::Char(ch)
            }
            TypeKind::Int => Value::Int(bits as i64),
            TypeKind::Float => Value::Float(f64::from_bits(bits)),
            TypeKind::Time => Value::Time(bits as i64),
            TypeKind::Duration => Value::Duration(bits as i64),
            TypeKind::Choice => Value::inline_choice(bits as u32, InlinePayload::Empty),
            _ => unreachable!("native spill requires a scalar register"),
        };
        self.exec.write_value_reg(reg as usize, val);
    }

    fn kind(&self, reg: u32) -> TypeKind {
        let frame = self.exec.cur_frame();
        let ty = self.exec.file.functions[frame.function as usize].register_types[reg as usize];
        self.exec.file.types.get(ty).kind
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
        if self.exec.stack.frames.len() > depth {
            self.native_frame_bytes += self.exec.cur_frame().frame_bytes;
            if self.native_frame_bytes > MO_DEFAULT_STACK_SIZE as usize / 16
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
        self.exec.read_reg(reg as usize).as_tag()
    }

    extern "C" fn rem_float(&mut self, lhs: f64, rhs: f64) -> f64 {
        lhs % rhs
    }
}

impl ExecCtx<'_, '_, '_> {
    pub(crate) fn run_loop_jit(&mut self, jit: &CompiledJitImage) -> StepOutcome {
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
            let (function, pc) = (self.cur_frame().function, self.cur_frame().pc);
            if !jit.can_enter(function) && self.keep_running.is_none() {
                return self.run_loop_fast();
            }
            let mut state = State {
                base_depth: self.stack.frames.len(),
                native_frame_bytes: self.cur_frame().frame_bytes,
                exec: self,
                credit,
                outcome: None,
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
