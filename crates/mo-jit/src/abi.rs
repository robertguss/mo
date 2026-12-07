#![forbid(unsafe_code)]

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
            _ => unreachable!("invalid exit from native code"),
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

#[repr(C)]
pub struct JitHelperTable<C> {
    pub load: extern "C" fn(&mut C, u32) -> u64,
    pub spill: extern "C" fn(&mut C, u32, u64),
    pub leave: extern "C" fn(&mut C, u32, i64, u32),
    pub trap: extern "C" fn(&mut C, u32, i64, u32),
    pub step: extern "C" fn(&mut C, u32, i64) -> i64,
    pub credit: extern "C" fn(&mut C) -> i64,
    pub case_tag: extern "C" fn(&mut C, u32) -> u32,
    pub rem_float: extern "C" fn(&mut C, f64, f64) -> f64,
}

pub(crate) const LOAD: i32 = std::mem::offset_of!(JitHelperTable<()>, load) as i32;
pub(crate) const SPILL: i32 = std::mem::offset_of!(JitHelperTable<()>, spill) as i32;
pub(crate) const LEAVE: i32 = std::mem::offset_of!(JitHelperTable<()>, leave) as i32;
pub(crate) const TRAP: i32 = std::mem::offset_of!(JitHelperTable<()>, trap) as i32;
pub(crate) const REM_FLOAT: i32 = std::mem::offset_of!(JitHelperTable<()>, rem_float) as i32;

pub(crate) const STEP: i32 = std::mem::offset_of!(JitHelperTable<()>, step) as i32;
pub(crate) const CREDIT: i32 = std::mem::offset_of!(JitHelperTable<()>, credit) as i32;
pub(crate) const CASE_TAG: i32 = std::mem::offset_of!(JitHelperTable<()>, case_tag) as i32;
