use mo_base::Span;
use mo_syntax::{NodeId, TokenKind};

use crate::abilities::{AbilityArena, TypeArgument};
use crate::ids::{
    CheckedBindingId, CheckedConstId, CheckedExprId, CheckedFuncId, CheckedLambdaId,
    CheckedMatchId, CheckedPatternId, CheckedServiceId, CheckedSpecId, FuncSigId, ModuleId,
    ProofId, SymRef, TypeId,
};
use crate::load::ModuleSet;
use crate::modules::ModuleInterfaces;
use crate::signatures::Signatures;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferredExpression {
    pub syntax: NodeId,
    pub ty: TypeId,
    pub binding: Option<NodeId>,
    pub symbol: Option<SymRef>,
    pub native: Option<String>,
    pub field: Option<u32>,
    pub discarded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferredBody {
    pub items: Vec<InferredExpression>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstructorRef {
    Source(SymRef),
    Builtin(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedBinding {
    pub syntax: Option<NodeId>,
    pub name: String,
    pub span: Span,
    pub ty: TypeId,
    pub variable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckedAbilityUse {
    pub operand: Option<CheckedExprId>,
    pub implementation: ProofId,
    pub parameter: Option<TypeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckedPatternKind {
    Any,
    Bind,
    Literal,
    Tuple,
    List,
    Constructor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckedPatternPart {
    pub index: u32,
    pub pattern: CheckedPatternId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedPattern {
    pub kind: CheckedPatternKind,
    pub syntax: NodeId,
    pub ty: TypeId,
    pub binding: Option<CheckedBindingId>,
    pub constructor: Option<ConstructorRef>,
    pub arguments: Vec<TypeArgument>,
    pub abilities: Vec<CheckedAbilityUse>,
    pub parts: Vec<CheckedPatternPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedArm {
    pub syntax: NodeId,
    pub patterns: Vec<CheckedPatternId>,
    pub guard: Option<CheckedExprId>,
    pub body: CheckedExprId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedMatch {
    pub scrutinee: CheckedExprId,
    pub arms: Vec<CheckedArm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckedOr {
    Absent,
    Bool,
    Option,
    Result,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedTry {
    pub result: TypeId,
    pub failure: Option<ConstructorRef>,
    pub wrapper: Option<ConstructorRef>,
    pub arguments: Vec<TypeArgument>,
    pub abilities: Vec<CheckedAbilityUse>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedLambdaArg {
    pub callee_symbol: Option<SymRef>,
    pub callee_native: Option<String>,
    pub param_index: u32,
    pub task: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredCapabilityCapture {
    pub binding: CheckedBindingId,
    pub use_span: Span,
    pub decl_span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedLambda {
    pub number: u32,
    pub parameters: Vec<Option<CheckedBindingId>>,
    pub body: CheckedExprId,
    pub captures: Vec<CheckedBindingId>,
    pub scoped_call: Option<ScopedLambdaArg>,
    pub cap_captures: Vec<DeferredCapabilityCapture>,
    pub generic_captures: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedExpression {
    pub syntax: NodeId,
    pub ty: TypeId,
    pub operands: Vec<CheckedExprId>,
    pub operation: TokenKind,
    pub binding: Option<CheckedBindingId>,
    pub symbol: Option<SymRef>,
    pub native: Option<String>,
    pub service: Option<CheckedServiceId>,
    pub tool: Option<u32>,
    pub field: Option<u32>,
    pub receiver: Option<CheckedExprId>,
    pub user_ability: Option<(SymRef, u32)>,
    pub arguments: Vec<TypeArgument>,
    pub abilities: Vec<CheckedAbilityUse>,
    pub or_kind: CheckedOr,
    pub try_info: Option<CheckedTry>,
    pub pattern: Option<CheckedPatternId>,
    pub match_info: Option<CheckedMatchId>,
    pub lambda: Option<CheckedLambdaId>,
    pub assignment: bool,
    pub never: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckedBody {
    pub items: Vec<CheckedExpression>,
    pub root: Option<CheckedExprId>,
    pub capture_free_parameters: u32,
    pub bindings: Vec<CheckedBinding>,
    pub patterns: Vec<CheckedPattern>,
    pub matches: Vec<CheckedMatch>,
    pub lambdas: Vec<CheckedLambda>,
}

impl CheckedBody {
    #[must_use]
    pub fn expr(&self, id: CheckedExprId) -> &CheckedExpression {
        &self.items[id.index()]
    }

    #[must_use]
    pub fn binding(&self, id: CheckedBindingId) -> &CheckedBinding {
        &self.bindings[id.index()]
    }

    #[must_use]
    pub fn pattern(&self, id: CheckedPatternId) -> &CheckedPattern {
        &self.patterns[id.index()]
    }

    #[must_use]
    pub fn match_info(&self, id: CheckedMatchId) -> &CheckedMatch {
        &self.matches[id.index()]
    }

    #[must_use]
    pub fn lambda(&self, id: CheckedLambdaId) -> &CheckedLambda {
        &self.lambdas[id.index()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedFunction {
    pub signature: FuncSigId,
    pub symbol: SymRef,
    pub parameters: Vec<CheckedBindingId>,
    pub body: CheckedBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedConstant {
    pub symbol: SymRef,
    pub ty: TypeId,
    pub initializer: CheckedBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceReply {
    ReadOnly,
    Update,
    ResultUpdate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedServiceTool {
    pub name: NodeId,
    pub function: CheckedFuncId,
    pub reply: ServiceReply,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedServiceTimer {
    pub syntax: NodeId,
    pub function: CheckedFuncId,
    pub interval: CheckedBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecText {
    pub bytes: Vec<u8>,
    pub span: Span,
}

impl Default for SpecText {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            span: Span::NONE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedCondition {
    pub text: SpecText,
    pub expression: CheckedExprId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckedSpecKind {
    Example,
    Test,
    Promise,
    Anchor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedSpec {
    pub kind: CheckedSpecKind,
    pub syntax: NodeId,
    pub module: ModuleId,
    pub number: u32,
    pub subject: Option<CheckedFuncId>,
    pub promise: Option<CheckedSpecId>,
    pub text: SpecText,
    pub wording: Option<Vec<u8>>,
    pub parameters: Vec<CheckedBindingId>,
    pub body: CheckedBody,
    pub arguments: Vec<TypeArgument>,
    pub abilities: Vec<CheckedAbilityUse>,
    pub values: Vec<CheckedExprId>,
    pub conditions: Vec<CheckedCondition>,
    pub allows: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedServicePromise {
    pub spec: CheckedSpec,
    pub tool: Option<u32>,
    pub anchors: Vec<CheckedSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedService {
    pub syntax: NodeId,
    pub module: ModuleId,
    pub is_durable: bool,
    pub actor_symbol: SymRef,
    pub state: TypeId,
    pub initializer: CheckedBody,
    pub tools: Vec<CheckedServiceTool>,
    pub timers: Vec<CheckedServiceTimer>,
    pub promises: Vec<CheckedServicePromise>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiParamKind {
    Auth,
    AuthOptional,
    Request,
    SqliteDb,
    Actor,
    Capability,
    Path,
    QueryRequired,
    QueryOptional,
    Body,
    McpArg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiAuthMode {
    None,
    Required,
    Optional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiReplyKind {
    Response,
    ResultResponse,
    Unit,
    Json,
    ResultUnit,
    ResultJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiJobReplyKind {
    Unit,
    ResultUnit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiSqlite {
    pub syntax: NodeId,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiStatic {
    pub syntax: NodeId,
    pub prefix: String,
    pub dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiActor {
    pub syntax: NodeId,
    pub name: String,
    pub ty: TypeId,
    pub service_index: CheckedServiceId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiParam {
    pub kind: ApiParamKind,
    pub name: String,
    pub ty: TypeId,
    pub index: u32,
    pub json: Option<ProofId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiAuth {
    pub syntax: NodeId,
    pub principal: TypeId,
    pub function: CheckedFuncId,
    pub params: Vec<CheckedApiParam>,
    pub error_type: TypeId,
    pub error_json: Option<ProofId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiRoute {
    pub syntax: NodeId,
    pub method: ApiMethod,
    pub path: String,
    pub function: CheckedFuncId,
    pub auth_mode: ApiAuthMode,
    pub params: Vec<CheckedApiParam>,
    pub reply: ApiReplyKind,
    pub ok_type: Option<TypeId>,
    pub ok_json: Option<ProofId>,
    pub error_type: Option<TypeId>,
    pub error_json: Option<ProofId>,
    pub wraps: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiStatus {
    pub syntax: NodeId,
    pub error_enum: SymRef,
    pub variant: SymRef,
    pub status_code: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiWrap {
    pub syntax: NodeId,
    pub function: CheckedFuncId,
    pub params: Vec<CheckedApiParam>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiJob {
    pub syntax: NodeId,
    pub name: String,
    pub function: CheckedFuncId,
    pub has_schedule: bool,
    pub on_start: bool,
    pub interval_us: u64,
    pub params: Vec<CheckedApiParam>,
    pub reply: ApiJobReplyKind,
    pub error_type: Option<TypeId>,
    pub error_text: Option<ProofId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedApiMcpToolKind {
    ActorCall {
        actor_slot: u32,
        service_idx: CheckedServiceId,
        tool_idx: u32,
        read_only: bool,
        input_params: Vec<(String, TypeId, ProofId)>,
        output_ty: TypeId,
        output_json: Option<ProofId>,
        error_type: Option<TypeId>,
        error_json: Option<ProofId>,
    },
    HandlerFn {
        function: CheckedFuncId,
        auth_mode: ApiAuthMode,
        params: Vec<CheckedApiParam>,
        returns_result: bool,
        ok_type: TypeId,
        ok_json: Option<ProofId>,
        error_type: Option<TypeId>,
        error_json: Option<ProofId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiMcpTool {
    pub syntax: NodeId,
    pub name: String,
    pub description: Option<String>,
    pub kind: CheckedApiMcpToolKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApiMcp {
    pub syntax: NodeId,
    pub path: String,
    pub tools: Vec<CheckedApiMcpTool>,
    pub wraps: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedApi {
    pub syntax: NodeId,
    pub module: ModuleId,
    pub has_port: bool,
    pub port: u16,
    pub cors: Option<String>,
    pub sqlites: Vec<CheckedApiSqlite>,
    pub actors: Vec<CheckedApiActor>,
    pub statics: Vec<CheckedApiStatic>,
    pub jobs: Vec<CheckedApiJob>,
    pub wraps: Vec<CheckedApiWrap>,
    pub auth: Option<CheckedApiAuth>,
    pub routes: Vec<CheckedApiRoute>,
    pub mcps: Vec<CheckedApiMcp>,
    pub statuses: Vec<CheckedApiStatus>,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckedEntryResult {
    Unit,
    Status,
    Result,
    ResultStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedEntry {
    pub function: Option<CheckedFuncId>,
    pub result: CheckedEntryResult,
    pub capabilities: Vec<CheckedBindingId>,
    pub error_text: Option<ProofId>,
}

impl Default for CheckedEntry {
    fn default() -> Self {
        Self {
            function: None,
            result: CheckedEntryResult::Unit,
            capabilities: Vec::new(),
            error_text: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PurityRule {
    Service,
    Query,
    Migration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryInput {
    State,
    Failure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryEntryStatus {
    Accepted(CheckedFuncId),
    Refused,
    NoModule,
    NoFunction,
}

#[derive(Debug, Clone)]
pub struct CheckedProgram {
    pub modules: ModuleSet,
    pub interfaces: ModuleInterfaces,
    pub signatures: Signatures,
    pub abilities: AbilityArena,
    pub functions: Vec<CheckedFunction>,
    pub constants: Vec<CheckedConstant>,
    pub specs: Vec<CheckedSpec>,
    pub services: Vec<CheckedService>,
    pub apis: Vec<CheckedApi>,
    pub entry: CheckedEntry,
}

impl CheckedProgram {
    #[must_use]
    pub fn function(&self, id: CheckedFuncId) -> &CheckedFunction {
        &self.functions[id.index()]
    }

    #[must_use]
    pub fn constant(&self, id: CheckedConstId) -> &CheckedConstant {
        &self.constants[id.index()]
    }

    #[must_use]
    pub fn spec(&self, id: CheckedSpecId) -> &CheckedSpec {
        &self.specs[id.index()]
    }

    #[must_use]
    pub fn service(&self, id: CheckedServiceId) -> &CheckedService {
        &self.services[id.index()]
    }
}
