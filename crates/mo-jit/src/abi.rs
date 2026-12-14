#![forbid(unsafe_code)]

const FRAME_HEADER_BYTES: usize = 80;
const CELL_AND_STATE_BYTES: usize = 17;

#[must_use]
pub const fn frame_size_bytes(register_count: usize) -> usize {
    (FRAME_HEADER_BYTES + register_count * CELL_AND_STATE_BYTES + 7) & !7
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum JitExit {
    Returned = 0,
    Yielded = 1,
    Suspend = 2,
    Trap = 3,
    Interpret = 4,
    Dispatch = 5,
}

impl JitExit {
    pub(crate) fn decode(status: u32) -> Self {
        match status {
            0 => Self::Returned,
            1 => Self::Yielded,
            2 => Self::Suspend,
            3 => Self::Trap,
            4 => Self::Interpret,
            5 => Self::Dispatch,
            _ => Self::Trap,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Trap {
    IntOverflow = 0,
    DivisionByZero = 1,
    DurationOverflow = 2,
    TimeBounds = 3,
}

impl Trap {
    #[must_use]
    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::IntOverflow),
            1 => Some(Self::DivisionByZero),
            2 => Some(Self::DurationOverflow),
            3 => Some(Self::TimeBounds),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ScalarKind {
    Unit = 0,
    Bool = 1,
    Byte = 2,
    Char = 3,
    Int = 4,
    Float = 5,
    Time = 6,
    Duration = 7,
    ChoiceTag = 8,
}

impl ScalarKind {
    #[must_use]
    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Unit),
            1 => Some(Self::Bool),
            2 => Some(Self::Byte),
            3 => Some(Self::Char),
            4 => Some(Self::Int),
            5 => Some(Self::Float),
            6 => Some(Self::Time),
            7 => Some(Self::Duration),
            8 => Some(Self::ChoiceTag),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum UnwindKind {
    Interpret = 0,
    DepthOrDispatch = 1,
    StackLimit = 2,
    TrapIntOverflow = 3,
    TrapDivisionByZero = 4,
    TrapDurationOverflow = 5,
    TrapTimeBounds = 6,
}

impl UnwindKind {
    #[must_use]
    pub const fn from_trap(trap: Trap) -> Self {
        match trap {
            Trap::IntOverflow => Self::TrapIntOverflow,
            Trap::DivisionByZero => Self::TrapDivisionByZero,
            Trap::DurationOverflow => Self::TrapDurationOverflow,
            Trap::TimeBounds => Self::TrapTimeBounds,
        }
    }

    #[must_use]
    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Interpret),
            1 => Some(Self::DepthOrDispatch),
            2 => Some(Self::StackLimit),
            3 => Some(Self::TrapIntOverflow),
            4 => Some(Self::TrapDivisionByZero),
            5 => Some(Self::TrapDurationOverflow),
            6 => Some(Self::TrapTimeBounds),
            _ => None,
        }
    }
}

#[repr(C)]
pub struct JitHelperTable<C> {
    pub load: extern "C" fn(&mut C, u32) -> u64,
    pub spill4: extern "C" fn(&mut C, u64, u64, u64, u64, u64),
    pub leave: extern "C" fn(&mut C, u32, i64, u32),
    pub trap: extern "C" fn(&mut C, u32, i64, u32),
    pub oom: extern "C" fn(&mut C, u32, i64),
    pub step: extern "C" fn(&mut C, u32, i64) -> i64,
    pub credit: extern "C" fn(&mut C) -> i64,
    pub case_tag: extern "C" fn(&mut C, u32) -> u32,
    pub rem_float: extern "C" fn(&mut C, f64, f64) -> f64,
    pub ref_ops4: extern "C" fn(&mut C, u32, u32, u32, u32),
    pub const_ref: extern "C" fn(&mut C, u32, u32),
    pub case_field_scalar: extern "C" fn(&mut C, u32, u32, u32) -> u64,
    pub case_field_ref: extern "C" fn(&mut C, u32, u32, u32),
    pub field_scalar: extern "C" fn(&mut C, u32, u32, u32) -> u64,
    pub field_ref: extern "C" fn(&mut C, u32, u32, u32),
    pub make_case_empty_ref: extern "C" fn(&mut C, u32, u32),
    pub make_case_inline: extern "C" fn(&mut C, u32, u32, u32, u64),
    pub make_case_boxed_scalars: extern "C" fn(&mut C, u32, u32, u32, u64, u64, u64) -> u32,
    pub set_has_int_call: extern "C" fn(&mut C, u32, i64, u32) -> i32,
    pub set_add_int: extern "C" fn(&mut C, u32, u32, i64) -> u32,
    pub list_append_int: extern "C" fn(&mut C, u32, u32, i64) -> u32,
    pub list_get_int: extern "C" fn(&mut C, u32, u32, i64) -> u32,
    pub list_get_ref: extern "C" fn(&mut C, u32, u32, i64) -> u32,
    pub list_size: extern "C" fn(&mut C, u32) -> i64,
    pub map_size: extern "C" fn(&mut C, u32) -> i64,
    pub map_get_int: extern "C" fn(&mut C, u32, u32, i64, u32) -> u32,
    pub map_set_int: extern "C" fn(&mut C, u32, u32, i64, i64) -> u32,
    pub map_update_int_leaf: extern "C" fn(&mut C, u32, i64, u32, u32, u32, i64, i64, u32) -> i64,
    pub text_byte_count: extern "C" fn(&mut C, u32) -> i64,
    pub text_trim: extern "C" fn(&mut C, u32, u32, u32) -> u32,
    pub text_ascii_case: extern "C" fn(&mut C, u32, u32, u32) -> u32,
    pub text_replace: extern "C" fn(&mut C, u32, u32, u32, u32) -> u32,
    pub text_words: extern "C" fn(&mut C, u32, u32) -> u32,
    pub fast_depth_left: extern "C" fn(&mut C) -> i64,
    pub fast_stack_left: extern "C" fn(&mut C) -> i64,
    pub unwind_start: extern "C" fn(&mut C, u32, u32, i64, u32, u32),
    pub unwind_caller: extern "C" fn(&mut C, u32, u32, u32, u32, u32),
    pub unwind_reg: extern "C" fn(&mut C, u32, u64),
    pub unwind_finish: extern "C" fn(&mut C, u32, u32, u32) -> u32,
}

pub(crate) const LOAD: i32 = std::mem::offset_of!(JitHelperTable<()>, load) as i32;
pub(crate) const SPILL4: i32 = std::mem::offset_of!(JitHelperTable<()>, spill4) as i32;
pub(crate) const LEAVE: i32 = std::mem::offset_of!(JitHelperTable<()>, leave) as i32;
pub(crate) const TRAP: i32 = std::mem::offset_of!(JitHelperTable<()>, trap) as i32;
pub(crate) const OOM: i32 = std::mem::offset_of!(JitHelperTable<()>, oom) as i32;
pub(crate) const STEP: i32 = std::mem::offset_of!(JitHelperTable<()>, step) as i32;
pub(crate) const CREDIT: i32 = std::mem::offset_of!(JitHelperTable<()>, credit) as i32;
pub(crate) const CASE_TAG: i32 = std::mem::offset_of!(JitHelperTable<()>, case_tag) as i32;
pub(crate) const REM_FLOAT: i32 = std::mem::offset_of!(JitHelperTable<()>, rem_float) as i32;
pub(crate) const REF_OPS4: i32 = std::mem::offset_of!(JitHelperTable<()>, ref_ops4) as i32;
pub(crate) const CONST_REF: i32 = std::mem::offset_of!(JitHelperTable<()>, const_ref) as i32;
pub(crate) const CASE_FIELD_SCALAR: i32 =
    std::mem::offset_of!(JitHelperTable<()>, case_field_scalar) as i32;
pub(crate) const CASE_FIELD_REF: i32 =
    std::mem::offset_of!(JitHelperTable<()>, case_field_ref) as i32;
pub(crate) const FIELD_SCALAR: i32 = std::mem::offset_of!(JitHelperTable<()>, field_scalar) as i32;
pub(crate) const FIELD_REF: i32 = std::mem::offset_of!(JitHelperTable<()>, field_ref) as i32;
pub(crate) const MAKE_CASE_EMPTY_REF: i32 =
    std::mem::offset_of!(JitHelperTable<()>, make_case_empty_ref) as i32;
pub(crate) const MAKE_CASE_INLINE: i32 =
    std::mem::offset_of!(JitHelperTable<()>, make_case_inline) as i32;
pub(crate) const MAKE_CASE_BOXED_SCALARS: i32 =
    std::mem::offset_of!(JitHelperTable<()>, make_case_boxed_scalars) as i32;
pub(crate) const SET_HAS_INT_CALL: i32 =
    std::mem::offset_of!(JitHelperTable<()>, set_has_int_call) as i32;
pub(crate) const SET_ADD_INT: i32 = std::mem::offset_of!(JitHelperTable<()>, set_add_int) as i32;
pub(crate) const LIST_APPEND_INT: i32 =
    std::mem::offset_of!(JitHelperTable<()>, list_append_int) as i32;
pub(crate) const LIST_GET_INT: i32 = std::mem::offset_of!(JitHelperTable<()>, list_get_int) as i32;
pub(crate) const LIST_GET_REF: i32 = std::mem::offset_of!(JitHelperTable<()>, list_get_ref) as i32;
pub(crate) const LIST_SIZE: i32 = std::mem::offset_of!(JitHelperTable<()>, list_size) as i32;
pub(crate) const MAP_SIZE: i32 = std::mem::offset_of!(JitHelperTable<()>, map_size) as i32;
pub(crate) const MAP_GET_INT: i32 = std::mem::offset_of!(JitHelperTable<()>, map_get_int) as i32;
pub(crate) const MAP_SET_INT: i32 = std::mem::offset_of!(JitHelperTable<()>, map_set_int) as i32;
pub(crate) const MAP_UPDATE_INT_LEAF: i32 =
    std::mem::offset_of!(JitHelperTable<()>, map_update_int_leaf) as i32;
pub(crate) const TEXT_BYTE_COUNT: i32 =
    std::mem::offset_of!(JitHelperTable<()>, text_byte_count) as i32;
pub(crate) const TEXT_TRIM: i32 = std::mem::offset_of!(JitHelperTable<()>, text_trim) as i32;
pub(crate) const TEXT_ASCII_CASE: i32 =
    std::mem::offset_of!(JitHelperTable<()>, text_ascii_case) as i32;
pub(crate) const TEXT_REPLACE: i32 = std::mem::offset_of!(JitHelperTable<()>, text_replace) as i32;
pub(crate) const TEXT_WORDS: i32 = std::mem::offset_of!(JitHelperTable<()>, text_words) as i32;
pub(crate) const FAST_DEPTH_LEFT: i32 =
    std::mem::offset_of!(JitHelperTable<()>, fast_depth_left) as i32;
pub(crate) const FAST_STACK_LEFT: i32 =
    std::mem::offset_of!(JitHelperTable<()>, fast_stack_left) as i32;
pub(crate) const UNWIND_START: i32 = std::mem::offset_of!(JitHelperTable<()>, unwind_start) as i32;
pub(crate) const UNWIND_CALLER: i32 =
    std::mem::offset_of!(JitHelperTable<()>, unwind_caller) as i32;
pub(crate) const UNWIND_REG: i32 = std::mem::offset_of!(JitHelperTable<()>, unwind_reg) as i32;
pub(crate) const UNWIND_FINISH: i32 =
    std::mem::offset_of!(JitHelperTable<()>, unwind_finish) as i32;

#[cfg(test)]
mod tests {
    use super::JitExit;

    #[test]
    fn decode_unknown_exit_status_returns_trap() {
        assert_eq!(JitExit::decode(0), JitExit::Returned);
        assert_eq!(JitExit::decode(1), JitExit::Yielded);
        assert_eq!(JitExit::decode(2), JitExit::Suspend);
        assert_eq!(JitExit::decode(3), JitExit::Trap);
        assert_eq!(JitExit::decode(4), JitExit::Interpret);
        assert_eq!(JitExit::decode(5), JitExit::Dispatch);
        assert_eq!(JitExit::decode(6), JitExit::Trap);
        assert_eq!(JitExit::decode(u32::MAX), JitExit::Trap);
    }
}
