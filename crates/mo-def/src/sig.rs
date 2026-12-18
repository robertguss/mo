use crate::Capability;
use crate::stdlib_types::StdlibTypeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigAbility {
    Equal,
    Hash,
    Number,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigType {
    Unit,
    Bool,
    Byte,
    Int,
    Float,
    Char,
    Time,
    Duration,
    Decimal,
    Range,
    Text,
    Bytes,
    BigInt,
    Ordering,
    Entry,
    FileError,
    NetworkError,
    SqliteValue,
    SqliteRows,
    SqliteError,
    SpawnOptions,
    SpawnError,
    ProcessError,
    SendError,
    ReceiveError,
    SwapError,
    ExitReason,
    HttpServerError,
    HttpWsMessage,
    Cap(Capability),
    Stdlib(StdlibTypeId),
    Param(u8),
    Option(&'static SigType),
    List(&'static SigType),
    Set(&'static SigType),
    Pid(&'static SigType),
    Mailbox(&'static SigType),
    InboxItem(&'static SigType),
    Result(&'static SigType, &'static SigType),
    Map(&'static SigType, &'static SigType),
    Tuple(&'static [SigType]),
    Fn(&'static [SigType], &'static SigType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigDesc {
    pub params: &'static [SigType],
    pub ret: SigType,
    pub constraint: Option<(u8, SigAbility)>,
}

impl SigDesc {
    pub const EMPTY: Self = Self {
        params: &[],
        ret: SigType::Unit,
        constraint: None,
    };
}
