use std::collections::HashMap;

use mo_base::Span;
use mo_def::Opcode;
use mo_def::core_ops::{
    CoreBase, CoreBigOp, CoreByteOp, CoreBytesOp, CoreCharOp, CoreCmpOp, CoreCompressOp,
    CoreCryptoOp, CoreDecOp, CoreFloatOp, CoreIntOp, CoreIoNullaryOp, CoreJsonOp,
    CoreListNullaryOp, CoreMapNullaryOp, CoreRangeOp, CoreRegexOp, CoreSetOp, CoreTextOp,
    CoreTimeOp, CoreTzOp, CoreUnicodeOp,
};
use mo_def::stdlib_types::StdlibTypeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TyId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExprId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ValueId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodegenHint {
    SkipLet {
        bound_nodes: u32,
    },
    Cursor {
        opcode: Opcode,
        fallback_primitive: ExprId,
        args: [ExprId; 2],
        subtree_nodes: u32,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CoreArena {
    tys: Vec<Ty>,
    exprs: Vec<Expr>,
    values: Vec<Value>,
    codegen_hints: Option<HashMap<ExprId, CodegenHint>>,
}

impl CoreArena {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tys: Vec::new(),
            exprs: Vec::new(),
            values: Vec::new(),
            codegen_hints: None,
        }
    }

    pub fn alloc_ty(&mut self, ty: Ty) -> TyId {
        let id = TyId(self.tys.len() as u32);
        self.tys.push(ty);
        id
    }

    #[must_use]
    pub fn ty(&self, id: TyId) -> &Ty {
        &self.tys[id.0 as usize]
    }

    #[must_use]
    pub fn ty_opt(&self, id: TyId) -> Option<&Ty> {
        self.tys.get(id.0 as usize)
    }

    pub fn ty_mut(&mut self, id: TyId) -> &mut Ty {
        &mut self.tys[id.0 as usize]
    }

    #[must_use]
    pub fn ty_count(&self) -> usize {
        self.tys.len()
    }

    pub fn alloc_expr(&mut self, expr: Expr) -> ExprId {
        let id = ExprId(self.exprs.len() as u32);
        self.exprs.push(expr);
        id
    }

    #[must_use]
    pub fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id.0 as usize]
    }

    #[must_use]
    pub fn expr_opt(&self, id: ExprId) -> Option<&Expr> {
        self.exprs.get(id.0 as usize)
    }

    pub fn expr_mut(&mut self, id: ExprId) -> &mut Expr {
        &mut self.exprs[id.0 as usize]
    }

    #[must_use]
    pub fn expr_count(&self) -> usize {
        self.exprs.len()
    }

    pub fn set_codegen_hint(&mut self, id: ExprId, hint: CodegenHint) {
        self.codegen_hints
            .get_or_insert_with(HashMap::new)
            .insert(id, hint);
    }

    #[must_use]
    pub fn codegen_hint(&self, id: ExprId) -> Option<CodegenHint> {
        self.codegen_hints.as_ref()?.get(&id).copied()
    }

    pub fn alloc_value(&mut self, value: Value) -> ValueId {
        let id = ValueId(self.values.len() as u32);
        self.values.push(value);
        id
    }

    #[must_use]
    pub fn value(&self, id: ValueId) -> &Value {
        &self.values[id.0 as usize]
    }

    #[must_use]
    pub fn value_opt(&self, id: ValueId) -> Option<&Value> {
        self.values.get(id.0 as usize)
    }

    pub fn value_mut(&mut self, id: ValueId) -> &mut Value {
        &mut self.values[id.0 as usize]
    }

    #[must_use]
    pub fn value_count(&self) -> usize {
        self.values.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoreInteger {
    pub digits: String,
    pub negative: bool,
}

impl CoreInteger {
    #[must_use]
    pub fn zero() -> Self {
        Self {
            digits: "0".to_string(),
            negative: false,
        }
    }

    #[must_use]
    pub fn from_i64(n: i64) -> Self {
        if n < 0 {
            Self {
                digits: n.unsigned_abs().to_string(),
                negative: true,
            }
        } else {
            Self {
                digits: n.to_string(),
                negative: false,
            }
        }
    }

    #[must_use]
    pub fn parse_decimal(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        let (mut negative, rest) = match raw.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, raw),
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let trimmed = rest.trim_start_matches('0');
        let digits = if trimmed.is_empty() {
            negative = false;
            "0"
        } else {
            trimmed
        };
        Some(Self {
            digits: digits.to_string(),
            negative,
        })
    }

    #[must_use]
    pub fn magnitude_le(&self, bound: &str) -> bool {
        self.digits.len() < bound.len()
            || (self.digits.len() == bound.len() && self.digits.as_bytes() <= bound.as_bytes())
    }

    #[must_use]
    pub fn canonical_parts(&self) -> Option<(bool, &str)> {
        if self.digits.is_empty() || !self.digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let trimmed = self.digits.trim_start_matches('0');
        if trimmed.is_empty() {
            Some((false, "0"))
        } else {
            Some((self.negative, trimmed))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoreNatural {
    pub digits: String,
}

impl CoreNatural {
    #[must_use]
    pub fn zero() -> Self {
        Self {
            digits: "0".to_string(),
        }
    }

    #[must_use]
    pub fn from_u64(n: u64) -> Self {
        Self {
            digits: n.to_string(),
        }
    }

    #[must_use]
    pub fn parse_decimal(raw: &str) -> Option<Self> {
        let int = CoreInteger::parse_decimal(raw)?;
        if int.negative {
            return None;
        }
        Some(Self { digits: int.digits })
    }

    #[must_use]
    pub fn to_usize_bounded(&self, limit: usize) -> Option<usize> {
        let mut value = 0usize;
        for b in self.digits.bytes() {
            if !b.is_ascii_digit() {
                return None;
            }
            let d = usize::from(b - b'0');
            if d > limit || value > (limit - d) / 10 {
                return None;
            }
            value = value * 10 + d;
        }
        Some(value)
    }

    #[must_use]
    pub fn canonical_digits(&self) -> Option<&str> {
        if self.digits.is_empty() || !self.digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let trimmed = self.digits.trim_start_matches('0');
        Some(if trimmed.is_empty() { "0" } else { trimmed })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cap {
    Console,
    Files,
    ReadFiles,
    Clock,
    Random,
    Args,
    Env,
    Network,
    Connection,
    Sqlite,
    Database,
    Command,
    SecureRandom,
    File,
    Process,
    Processes,
    MonitorRef,
    ProcessId,
    HttpServer,
    HttpListener,
    HttpExchange,
    HttpBodyReader,
    HttpBodyWriter,
    HttpSseStream,
    HttpWebSocket,
}

impl Cap {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Console => "console",
            Self::Files => "files",
            Self::ReadFiles => "readFiles",
            Self::Clock => "clock",
            Self::Random => "random",
            Self::Args => "args",
            Self::Env => "env",
            Self::Network => "network",
            Self::Connection => "connection",
            Self::Sqlite => "sqlite",
            Self::Database => "database",
            Self::Command => "command",
            Self::SecureRandom => "secureRandom",
            Self::File => "file",
            Self::Process => "process",
            Self::Processes => "processes",
            Self::MonitorRef => "monitorRef",
            Self::ProcessId => "processId",
            Self::HttpServer => "httpServer",
            Self::HttpListener => "httpListener",
            Self::HttpExchange => "httpExchange",
            Self::HttpBodyReader => "httpBodyReader",
            Self::HttpBodyWriter => "httpBodyWriter",
            Self::HttpSseStream => "httpSseStream",
            Self::HttpWebSocket => "httpWebSocket",
        }
    }

    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "console" => Some(Self::Console),
            "files" => Some(Self::Files),
            "readFiles" => Some(Self::ReadFiles),
            "clock" => Some(Self::Clock),
            "random" => Some(Self::Random),
            "args" => Some(Self::Args),
            "env" => Some(Self::Env),
            "network" => Some(Self::Network),
            "connection" => Some(Self::Connection),
            "sqlite" => Some(Self::Sqlite),
            "database" => Some(Self::Database),
            "command" => Some(Self::Command),
            "secureRandom" => Some(Self::SecureRandom),
            "file" => Some(Self::File),
            "process" => Some(Self::Process),
            "processes" => Some(Self::Processes),
            "monitorRef" => Some(Self::MonitorRef),
            "processId" => Some(Self::ProcessId),
            "httpServer" => Some(Self::HttpServer),
            "httpListener" => Some(Self::HttpListener),
            "httpExchange" => Some(Self::HttpExchange),
            "httpBodyReader" => Some(Self::HttpBodyReader),
            "httpBodyWriter" => Some(Self::HttpBodyWriter),
            "httpSseStream" => Some(Self::HttpSseStream),
            "httpWebSocket" => Some(Self::HttpWebSocket),
            _ => None,
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Console => "Console",
            Self::Files => "Files",
            Self::ReadFiles => "ReadFiles",
            Self::Clock => "Clock",
            Self::Random => "Random",
            Self::Args => "Args",
            Self::Env => "Env",
            Self::Network => "Network",
            Self::Connection => "Connection",
            Self::Sqlite => "Sqlite",
            Self::Database => "Sqlite.Database",
            Self::Command => "Command",
            Self::SecureRandom => "SecureRandom",
            Self::File => "Files.File",
            Self::Process => "Command.Process",
            Self::Processes => "Processes",
            Self::MonitorRef => "MonitorRef",
            Self::ProcessId => "ProcessId",
            Self::HttpServer => "HttpServer",
            Self::HttpListener => "HttpServer.Listener",
            Self::HttpExchange => "HttpServer.Exchange",
            Self::HttpBodyReader => "HttpServer.BodyReader",
            Self::HttpBodyWriter => "HttpServer.BodyWriter",
            Self::HttpSseStream => "HttpServer.SseStream",
            Self::HttpWebSocket => "HttpServer.WebSocket",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ty {
    Int,
    BigInt,
    Byte,
    Decimal,
    Float,
    Bool,
    Char,
    Text,
    Bytes,
    Unit,
    Range,
    Time,
    Duration,
    Tuple(Vec<TyId>),
    List(TyId),
    Map { key: TyId, value: TyId },
    Set(TyId),
    Data(String),
    Option(TyId),
    Result { ok: TyId, err: TyId },
    Ordering,
    FileError,
    Entry,
    EntryKind,
    Simulation,
    SimulationError,
    NetworkError,
    SqliteValue,
    SqliteRows,
    SendError,
    ReceiveError,
    SpawnError,
    ProcessError,
    SwapError,
    ExitReason,
    SpawnOptions,
    Pid(TyId),
    Mailbox(TyId),
    InboxItem(TyId),
    HttpServerError,
    HttpWsMessage,
    SqliteError,
    Stdlib(StdlibTypeId),
    Fn { params: Vec<TyId>, ret: TyId },
    Cap(Cap),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lit {
    Int(CoreInteger),
    BigInt(CoreInteger),
    Byte(CoreInteger),
    Decimal(CoreInteger),
    Float(u64),
    Bool(bool),
    Char(char),
    Text(String),
    Bytes(Vec<CoreInteger>),
    Unit,
    Time(CoreInteger),
    Duration(CoreInteger),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListOp {
    Lit(CoreNatural),
    Nullary(CoreListNullaryOp),
    Zip(TyId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapOp {
    Nullary(CoreMapNullaryOp),
    Lit(CoreNatural),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoOp {
    Process(mo_def::core_ops::CoreProcessOp, TyId),
    ProcessSwap(TyId, TyId),
    Nullary(CoreIoNullaryOp),
    ReadText { ro: bool },
    ReadBytes { ro: bool },
    List { ro: bool },
    Entries { ro: bool },
    Exists { ro: bool },
    Within { ro: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimOp {
    Start {
        descriptor: CoreNatural,
    },
    Send {
        descriptor: CoreNatural,
        tool: CoreNatural,
        arguments: Vec<TyId>,
        result: TyId,
    },
    Advance,
    Crash,
    Restart,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prim {
    Int(CoreIntOp),
    Big(CoreBigOp),
    Byte(CoreByteOp),
    Dec(CoreDecOp),
    Float(CoreFloatOp),
    Not,
    Cmp { base: CoreBase, op: CoreCmpOp },
    Char(CoreCharOp),
    Text(CoreTextOp),
    Bytes(CoreBytesOp),
    Range(CoreRangeOp),
    Unicode16(CoreUnicodeOp),
    Crypto(CoreCryptoOp),
    Tz(CoreTzOp),
    Compress(CoreCompressOp),
    Regex(CoreRegexOp),
    Json(CoreJsonOp),
    Sim(SimOp),
    Time(CoreTimeOp),
    List { ty: TyId, op: ListOp },
    Map { key: TyId, value: TyId, op: MapOp },
    Set { ty: TyId, op: CoreSetOp },
    Eq(TyId),
    Structural(TyId),
    Io(IoOp),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub ty: TyId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm {
    pub ctor: String,
    pub names: Vec<String>,
    pub body: ExprId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Lit(Lit),
    Var(String),
    Global(String),
    Let {
        name: String,
        bound: ExprId,
        body: ExprId,
    },
    Lam {
        params: Vec<Param>,
        body: ExprId,
    },
    App {
        func: ExprId,
        args: Vec<ExprId>,
    },
    Call {
        name: String,
        args: Vec<ExprId>,
    },
    Tuple(Vec<ExprId>),
    Proj {
        expr: ExprId,
        index: CoreNatural,
    },
    Con {
        ty: TyId,
        ctor: String,
        args: Vec<ExprId>,
    },
    Case {
        expr: ExprId,
        arms: Vec<Arm>,
    },
    If {
        cond: ExprId,
        then_: ExprId,
        else_: ExprId,
    },
    Prim {
        prim: Prim,
        args: Vec<ExprId>,
    },
    Stop(String),
    StopExpr(ExprId),
    Fail(ExprId),
    Join {
        name: String,
        params: Vec<Param>,
        body: ExprId,
        rest: ExprId,
    },
    Jump {
        name: String,
        args: Vec<ExprId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtorDecl {
    pub name: String,
    pub fields: Vec<Param>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDecl {
    pub name: String,
    pub ctors: Vec<CtorDecl>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FnKind {
    Function,
    Test,
    Example,
    Promise,
    Anchor,
}

impl FnKind {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Test => "test",
            Self::Example => "example",
            Self::Promise => "promise",
            Self::Anchor => "anchor",
        }
    }

    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "function" => Some(Self::Function),
            "test" => Some(Self::Test),
            "example" => Some(Self::Example),
            "promise" => Some(Self::Promise),
            "anchor" => Some(Self::Anchor),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnDecl {
    pub name: String,
    pub params: Vec<Param>,
    pub ret: TyId,
    pub body: ExprId,
    pub module: String,
    pub kind: FnKind,
    pub const_count: CoreNatural,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstDecl {
    pub name: String,
    pub ty: TyId,
    pub body: ExprId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingMeta {
    pub node: u32,
    pub slot: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureMeta {
    pub node: u32,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyMeta {
    pub spans: Vec<Option<Span>>,
    pub params: Vec<Option<String>>,
    pub bindings: Vec<BindingMeta>,
    pub closures: Vec<ClosureMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecLine {
    pub span: Option<Span>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnMeta {
    pub name: String,
    pub span: Option<Span>,
    pub text: Option<String>,
    pub body: BodyMeta,
    pub subject: Option<u32>,
    pub allows: Option<bool>,
    pub lines: Vec<SpecLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstMeta {
    pub name: String,
    pub span: Option<Span>,
    pub body: BodyMeta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExposedType {
    pub index: u32,
    pub contents_exposed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleMeta {
    pub name: String,
    pub data: Vec<u32>,
    pub funs: Vec<u32>,
    pub consts: Vec<u32>,
    pub exposed_types: Vec<ExposedType>,
    pub exposed_funs: Vec<u32>,
    pub allow: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceMetadata {
    pub files: Vec<String>,
    pub file_bytes: Vec<Vec<u8>>,
    pub modules: Vec<ModuleMeta>,
    pub funs: Vec<FnMeta>,
    pub consts: Vec<ConstMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Metadata {
    #[default]
    NoSource,
    Source(Box<SourceMetadata>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub data: Vec<DataDecl>,
    pub funs: Vec<FnDecl>,
    pub consts: Vec<ConstDecl>,
    pub entry: String,
    pub metadata: Metadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceTool {
    pub name: String,
    pub function: u32,
    pub read_only: bool,
    pub description: String,
    pub argument_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceTimer {
    pub function: u32,
    pub interval: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub start: u32,
    pub token_env: String,
    pub tools: Vec<ServiceTool>,
    pub timers: Vec<ServiceTimer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceShape {
    pub is_struct: bool,
    pub unnamed: Vec<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Services {
    pub items: Vec<Service>,
    pub data_shapes: Vec<ServiceShape>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub name: String,
    pub value: ValueId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(CoreInteger),
    BigInt(CoreInteger),
    Byte(CoreInteger),
    Decimal(CoreInteger),
    Float(u64),
    Bool(bool),
    Char(char),
    Text(String),
    Bytes(Vec<CoreInteger>),
    Unit,
    Time(CoreInteger),
    Duration(CoreInteger),
    Range {
        start: CoreInteger,
        end: CoreInteger,
    },
    Tuple(Vec<ValueId>),
    List(Vec<ValueId>),
    Map(Vec<(ValueId, ValueId)>),
    Set(Vec<ValueId>),
    Con {
        ctor: String,
        fields: Vec<ValueId>,
    },
    Closure {
        env: Vec<Binding>,
        params: Vec<Param>,
        body: ExprId,
        consts: Vec<Binding>,
    },
    Cap {
        cap: Cap,
        root: Option<String>,
        fake: Option<CoreNatural>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomState {
    pub s0: u64,
    pub s1: u64,
    pub s2: u64,
    pub s3: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapState {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<String>,
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    pub files: Vec<(String, String)>,
    pub now: CoreInteger,
    pub random: RandomState,
    pub folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct World {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<String>,
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    pub files: Vec<(String, String)>,
    pub now: CoreInteger,
    pub random: RandomState,
    pub folders: Vec<String>,
    pub fakes: Vec<CapState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bug {
    Overflow(String),
    DivByZero,
    Stop(String),
    Outside(String),
    RepeatedKey,
    FileFolderConflict(String),
    FilePathInvalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ok {
        value: ValueId,
        world: World,
    },
    Stopped {
        bug: Bug,
        world: World,
    },
    Failed {
        detail: String,
        world: World,
    },
    Jumped {
        name: String,
        values: Vec<ValueId>,
        world: World,
    },
    Wrong(String),
    OutOfFuel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effects {
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    pub files: Vec<(String, String)>,
    pub folders: Vec<String>,
    pub fakes: Vec<CapState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Returned { value: String, effects: Effects },
    Stopped { bug: Bug, effects: Effects },
    Failed { detail: String, effects: Effects },
    OutOfFuel,
    Wrong(String),
    ParseError(String),
    IllTyped(String),
    InvalidRun(String),
    IoError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Entry(Vec<ValueId>),
    Test(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub program: Program,
    pub world: World,
    pub selection: Selection,
    pub fuel: CoreNatural,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoreTextKind {
    Type,
    Cap,
    Literal,
    Primitive,
    Expr,
    Program,
    Value,
    World,
    Bug,
    Outcome,
    Effects,
    Report,
    Selection,
    Run,
    CapState,
    RandomState,
}

impl CoreTextKind {
    #[must_use]
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Cap => "cap",
            Self::Literal => "literal",
            Self::Primitive => "primitive",
            Self::Expr => "expr",
            Self::Program => "program",
            Self::Value => "value",
            Self::World => "world",
            Self::Bug => "bug",
            Self::Outcome => "outcome",
            Self::Effects => "effects",
            Self::Report => "report",
            Self::Selection => "selection",
            Self::Run => "run",
            Self::CapState => "cap-state",
            Self::RandomState => "random-state",
        }
    }

    #[must_use]
    pub fn from_cli_name(s: &str) -> Option<Self> {
        match s {
            "type" => Some(Self::Type),
            "cap" => Some(Self::Cap),
            "literal" => Some(Self::Literal),
            "primitive" => Some(Self::Primitive),
            "expr" => Some(Self::Expr),
            "program" => Some(Self::Program),
            "value" => Some(Self::Value),
            "world" => Some(Self::World),
            "bug" => Some(Self::Bug),
            "outcome" => Some(Self::Outcome),
            "effects" => Some(Self::Effects),
            "report" => Some(Self::Report),
            "selection" => Some(Self::Selection),
            "run" => Some(Self::Run),
            "cap-state" => Some(Self::CapState),
            "random-state" => Some(Self::RandomState),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreDocument {
    Type(TyId),
    Cap(Cap),
    Literal(Lit),
    Primitive(Prim),
    Expr(ExprId),
    Program(Program),
    Value(ValueId),
    World(World),
    Bug(Bug),
    Outcome(Outcome),
    Effects(Effects),
    Report(Report),
    Selection(Selection),
    Run(Run),
    CapState(CapState),
    RandomState(RandomState),
}

impl CoreDocument {
    #[must_use]
    pub const fn kind(&self) -> CoreTextKind {
        match self {
            Self::Type(_) => CoreTextKind::Type,
            Self::Cap(_) => CoreTextKind::Cap,
            Self::Literal(_) => CoreTextKind::Literal,
            Self::Primitive(_) => CoreTextKind::Primitive,
            Self::Expr(_) => CoreTextKind::Expr,
            Self::Program(_) => CoreTextKind::Program,
            Self::Value(_) => CoreTextKind::Value,
            Self::World(_) => CoreTextKind::World,
            Self::Bug(_) => CoreTextKind::Bug,
            Self::Outcome(_) => CoreTextKind::Outcome,
            Self::Effects(_) => CoreTextKind::Effects,
            Self::Report(_) => CoreTextKind::Report,
            Self::Selection(_) => CoreTextKind::Selection,
            Self::Run(_) => CoreTextKind::Run,
            Self::CapState(_) => CoreTextKind::CapState,
            Self::RandomState(_) => CoreTextKind::RandomState,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCore<T> {
    pub arena: CoreArena,
    pub value: T,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_integers_naturals_caps_and_document_kinds_roundtrip() {
        let mut arena = CoreArena::new();
        let ty_id = arena.alloc_ty(Ty::Int);
        assert_eq!(arena.ty_count(), 1);
        assert_eq!(arena.ty_opt(ty_id), Some(&Ty::Int));
        assert!(arena.ty_opt(TyId(99)).is_none());
        *arena.ty_mut(ty_id) = Ty::Bool;
        assert_eq!(arena.ty(ty_id), &Ty::Bool);

        let expr_id = arena.alloc_expr(Expr::Lit(Lit::Unit));
        assert_eq!(arena.expr_count(), 1);
        assert_eq!(arena.expr_opt(expr_id), Some(&Expr::Lit(Lit::Unit)));
        assert!(arena.expr_opt(ExprId(99)).is_none());
        *arena.expr_mut(expr_id) = Expr::Lit(Lit::Bool(true));
        assert_eq!(arena.expr(expr_id), &Expr::Lit(Lit::Bool(true)));
        assert!(arena.codegen_hint(expr_id).is_none());
        arena.set_codegen_hint(expr_id, CodegenHint::SkipLet { bound_nodes: 3 });
        assert_eq!(
            arena.codegen_hint(expr_id),
            Some(CodegenHint::SkipLet { bound_nodes: 3 })
        );

        let val_id = arena.alloc_value(Value::Unit);
        assert_eq!(arena.value_count(), 1);
        assert_eq!(arena.value_opt(val_id), Some(&Value::Unit));
        assert!(arena.value_opt(ValueId(99)).is_none());
        *arena.value_mut(val_id) = Value::Bool(false);
        assert_eq!(arena.value(val_id), &Value::Bool(false));

        assert_eq!(CoreInteger::zero().canonical_parts(), Some((false, "0")));
        assert_eq!(
            CoreInteger::from_i64(-42).canonical_parts(),
            Some((true, "42"))
        );
        assert_eq!(
            CoreInteger::from_i64(7).canonical_parts(),
            Some((false, "7"))
        );
        assert_eq!(
            CoreInteger::parse_decimal("-000"),
            Some(CoreInteger::zero())
        );
        assert_eq!(
            CoreInteger::parse_decimal("-00123"),
            Some(CoreInteger {
                digits: "123".to_string(),
                negative: true
            })
        );
        assert!(CoreInteger::parse_decimal("").is_none());
        assert!(CoreInteger::parse_decimal("-").is_none());
        assert!(CoreInteger::parse_decimal("12a").is_none());
        assert!(CoreInteger::from_i64(99).magnitude_le("100"));
        assert!(CoreInteger::from_i64(100).magnitude_le("100"));
        assert!(!CoreInteger::from_i64(101).magnitude_le("100"));
        assert_eq!(
            CoreInteger {
                digits: "000".to_string(),
                negative: true
            }
            .canonical_parts(),
            Some((false, "0"))
        );
        assert!(
            CoreInteger {
                digits: "x".to_string(),
                negative: false
            }
            .canonical_parts()
            .is_none()
        );

        assert_eq!(CoreNatural::zero().canonical_digits(), Some("0"));
        assert_eq!(CoreNatural::from_u64(42).to_usize_bounded(100), Some(42));
        assert!(CoreNatural::from_u64(101).to_usize_bounded(100).is_none());
        assert_eq!(
            CoreNatural::parse_decimal("007").and_then(|n| n.to_usize_bounded(10)),
            Some(7)
        );
        assert!(CoreNatural::parse_decimal("-1").is_none());
        assert_eq!(
            CoreNatural {
                digits: "000".to_string()
            }
            .canonical_digits(),
            Some("0")
        );
        assert!(
            CoreNatural {
                digits: "1a".to_string()
            }
            .canonical_digits()
            .is_none()
        );
        assert!(
            CoreNatural {
                digits: "1a".to_string()
            }
            .to_usize_bounded(100)
            .is_none()
        );

        let all_caps = [
            Cap::Console,
            Cap::Files,
            Cap::ReadFiles,
            Cap::Clock,
            Cap::Random,
            Cap::Args,
            Cap::Env,
            Cap::Network,
            Cap::Connection,
            Cap::Sqlite,
            Cap::Database,
            Cap::Command,
            Cap::SecureRandom,
            Cap::File,
            Cap::Process,
            Cap::Processes,
            Cap::MonitorRef,
            Cap::ProcessId,
            Cap::HttpServer,
            Cap::HttpListener,
            Cap::HttpExchange,
            Cap::HttpBodyReader,
            Cap::HttpBodyWriter,
            Cap::HttpSseStream,
            Cap::HttpWebSocket,
        ];
        for cap in all_caps {
            assert_eq!(Cap::from_wire(cap.wire_name()), Some(cap));
            assert!(!cap.display_name().is_empty());
        }
        assert!(Cap::from_wire("unknown_cap").is_none());

        for kind in [
            FnKind::Function,
            FnKind::Test,
            FnKind::Example,
            FnKind::Promise,
            FnKind::Anchor,
        ] {
            assert_eq!(FnKind::from_wire(kind.wire_name()), Some(kind));
        }
        assert!(FnKind::from_wire("nope").is_none());

        for tk in [
            CoreTextKind::Type,
            CoreTextKind::Cap,
            CoreTextKind::Literal,
            CoreTextKind::Primitive,
            CoreTextKind::Expr,
            CoreTextKind::Program,
            CoreTextKind::Value,
            CoreTextKind::World,
            CoreTextKind::Bug,
            CoreTextKind::Outcome,
            CoreTextKind::Effects,
            CoreTextKind::Report,
            CoreTextKind::Selection,
            CoreTextKind::Run,
            CoreTextKind::CapState,
            CoreTextKind::RandomState,
        ] {
            assert_eq!(CoreTextKind::from_cli_name(tk.cli_name()), Some(tk));
        }
        assert!(CoreTextKind::from_cli_name("nope").is_none());

        assert_eq!(CoreDocument::Type(ty_id).kind(), CoreTextKind::Type);
        assert_eq!(CoreDocument::Cap(Cap::Console).kind(), CoreTextKind::Cap);
        assert_eq!(
            CoreDocument::Literal(Lit::Unit).kind(),
            CoreTextKind::Literal
        );
        assert_eq!(
            CoreDocument::Primitive(Prim::Int(CoreIntOp::Add)).kind(),
            CoreTextKind::Primitive
        );
        assert_eq!(CoreDocument::Expr(expr_id).kind(), CoreTextKind::Expr);
        assert_eq!(CoreDocument::Value(val_id).kind(), CoreTextKind::Value);
        assert_eq!(CoreDocument::Bug(Bug::DivByZero).kind(), CoreTextKind::Bug);
        assert_eq!(
            CoreDocument::Outcome(Outcome::OutOfFuel).kind(),
            CoreTextKind::Outcome
        );
        assert_eq!(
            CoreDocument::Report(Report::OutOfFuel).kind(),
            CoreTextKind::Report
        );
        assert_eq!(
            CoreDocument::Selection(Selection::Entry(Vec::new())).kind(),
            CoreTextKind::Selection
        );
        assert_eq!(
            CoreDocument::RandomState(RandomState {
                s0: 0,
                s1: 0,
                s2: 0,
                s3: 0,
            })
            .kind(),
            CoreTextKind::RandomState
        );
    }
}
