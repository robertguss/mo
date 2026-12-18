use mo_base::{DiagBag, Diagnostic, ErrorCode, Span};
use mo_def::MO_CORE_TEXT_VERSION;
use mo_def::core_ops::{
    CoreBase, CoreBigOp, CoreByteOp, CoreBytesOp, CoreCharOp, CoreCmpOp, CoreCompressOp,
    CoreCryptoOp, CoreDecOp, CoreFloatOp, CoreIntOp, CoreIoNullaryOp, CoreJsonOp,
    CoreListNullaryOp, CoreMapNullaryOp, CoreRangeOp, CoreRegexOp, CoreSetOp, CoreTextOp,
    CoreTimeOp, CoreTzOp, CoreUnicodeOp,
};
use mo_def::limits::{
    MO_LIMIT_CORE_DEPTH, MO_LIMIT_CORE_NODES, MO_LIMIT_CORE_SCRATCH_SIZE, MO_LIMIT_CORE_TEXT_SIZE,
};

use crate::ir::{
    Arm, Binding, BindingMeta, BodyMeta, Bug, Cap, CapState, ClosureMeta, ConstDecl, ConstMeta,
    CoreArena, CoreDocument, CoreInteger, CoreNatural, CoreTextKind, CtorDecl, DataDecl, Effects,
    ExposedType, Expr, ExprId, FnDecl, FnKind, FnMeta, IoOp, ListOp, Lit, MapOp, Metadata,
    ModuleMeta, Outcome, Param, ParsedCore, Prim, Program, RandomState, Report, Run, Selection,
    SimOp, SourceMetadata, SpecLine, Ty, TyId, Value, ValueId, World,
};
use crate::metadata::metadata_valid;
use crate::printer::print_document;

#[derive(Debug)]
enum SexpKind {
    Node(Vec<u32>),
    Atom(usize, usize),
    Str(String),
}

#[derive(Debug)]
struct Sexp {
    start: u32,
    end: u32,
    kind: SexpKind,
}

struct ParseErr {
    code: ErrorCode,
    start: u32,
    end: u32,
    message: &'static str,
}

type PResult<T> = Result<T, ParseErr>;

fn err_at(code: ErrorCode, start: usize, end: usize, message: &'static str) -> ParseErr {
    ParseErr {
        code,
        start: start as u32,
        end: end as u32,
        message,
    }
}

struct SexpPool<'a> {
    input: &'a str,
    nodes: Vec<Sexp>,
}

impl<'a> SexpPool<'a> {
    fn get(&self, id: u32) -> &Sexp {
        &self.nodes[id as usize]
    }

    fn err_node(&self, id: u32, code: ErrorCode, message: &'static str) -> ParseErr {
        let sx = self.get(id);
        ParseErr {
            code,
            start: sx.start,
            end: sx.end,
            message,
        }
    }

    fn atom_str(&self, id: u32) -> Option<&'a str> {
        match self.get(id).kind {
            SexpKind::Atom(s, e) => Some(&self.input[s..e]),
            SexpKind::Node(_) | SexpKind::Str(_) => None,
        }
    }

    fn atom_is(&self, id: u32, expected: &str) -> bool {
        self.atom_str(id) == Some(expected)
    }

    fn expect_node(&self, id: u32, msg: &'static str) -> PResult<&[u32]> {
        match &self.get(id).kind {
            SexpKind::Node(children) => Ok(children),
            SexpKind::Atom(_, _) | SexpKind::Str(_) => {
                Err(self.err_node(id, ErrorCode::CoreField, msg))
            }
        }
    }

    fn expect_string(&self, id: u32) -> PResult<String> {
        match &self.get(id).kind {
            SexpKind::Str(s) => Ok(s.clone()),
            SexpKind::Node(_) | SexpKind::Atom(_, _) => {
                Err(self.err_node(id, ErrorCode::CoreField, "expected string"))
            }
        }
    }
}

const fn is_white(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

const fn is_boundary(c: u8) -> bool {
    is_white(c) || matches!(c, b'(' | b')' | b'"' | b';')
}

const fn hex_digit(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a') as u32 + 10),
        b'A'..=b'F' => Some((c - b'A') as u32 + 10),
        _ => None,
    }
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() {
        if is_white(bytes[*pos]) {
            *pos += 1;
        } else if bytes[*pos] == b';' {
            while *pos < bytes.len() && bytes[*pos] != b'\n' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn read_string(input: &str, pos: &mut usize) -> PResult<String> {
    let bytes = input.as_bytes();
    let start = *pos;
    *pos += 1;
    let mut out = String::new();
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b == b'"' {
            *pos += 1;
            return Ok(out);
        }
        if b < 32 || b == 127 {
            let at = *pos;
            *pos += 1;
            return Err(err_at(
                ErrorCode::CoreEscape,
                at,
                at + 1,
                "raw control in string",
            ));
        }
        if b != b'\\' {
            let run_start = *pos;
            while *pos < bytes.len() {
                let c = bytes[*pos];
                if c == b'"' || c == b'\\' || c < 32 || c == 127 {
                    break;
                }
                *pos += 1;
            }
            out.push_str(&input[run_start..*pos]);
            continue;
        }
        *pos += 1;
        if *pos == bytes.len() {
            return Err(err_at(
                ErrorCode::CoreEscape,
                start,
                *pos,
                "unterminated string escape",
            ));
        }
        let esc = bytes[*pos];
        *pos += 1;
        let ch = match esc {
            b'"' => '"',
            b'\\' => '\\',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                if *pos == bytes.len() || bytes[*pos] != b'{' {
                    if *pos < bytes.len() {
                        *pos += 1;
                    }
                    return Err(err_at(
                        ErrorCode::CoreEscape,
                        start,
                        *pos,
                        "expected Unicode escape braces",
                    ));
                }
                *pos += 1;
                let mut digits = 0usize;
                let mut decoded = 0u32;
                while *pos < bytes.len() && bytes[*pos] != b'}' {
                    let c = bytes[*pos];
                    *pos += 1;
                    let Some(d) = hex_digit(c) else {
                        return Err(err_at(
                            ErrorCode::CoreEscape,
                            start,
                            *pos,
                            "Unicode escape needs 1 to 6 hex digits",
                        ));
                    };
                    digits += 1;
                    if digits > 6 {
                        return Err(err_at(
                            ErrorCode::CoreEscape,
                            start,
                            *pos,
                            "Unicode escape needs 1 to 6 hex digits",
                        ));
                    }
                    decoded = decoded * 16 + d;
                }
                if digits == 0 || *pos == bytes.len() {
                    return Err(err_at(
                        ErrorCode::CoreEscape,
                        start,
                        *pos,
                        "incomplete Unicode escape",
                    ));
                }
                *pos += 1;
                let Some(scalar) = char::from_u32(decoded) else {
                    return Err(err_at(
                        ErrorCode::CoreEscape,
                        start,
                        *pos,
                        "not a Unicode scalar",
                    ));
                };
                scalar
            }
            _ => {
                return Err(err_at(
                    ErrorCode::CoreEscape,
                    *pos - 2,
                    *pos,
                    "unknown string escape",
                ));
            }
        };
        out.push(ch);
    }
    Err(err_at(
        ErrorCode::CoreSyntax,
        start,
        *pos,
        "unterminated string or exhausted string buffer",
    ))
}

fn lex<'a>(input: &'a str) -> PResult<(SexpPool<'a>, u32)> {
    let bytes = input.as_bytes();
    let max_nodes = MO_LIMIT_CORE_NODES as usize;
    let max_depth = MO_LIMIT_CORE_DEPTH as usize;
    let mut nodes: Vec<Sexp> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    let mut root: Option<u32> = None;
    let mut pos = 0usize;

    loop {
        skip_ws(bytes, &mut pos);
        if pos == bytes.len() {
            break;
        }
        if bytes[pos] == b')' {
            let Some(parent_id) = stack.pop() else {
                return Err(err_at(
                    ErrorCode::CoreSyntax,
                    pos,
                    pos + 1,
                    "unexpected closing parenthesis",
                ));
            };
            pos += 1;
            nodes[parent_id as usize].end = pos as u32;
            continue;
        }
        if root.is_some() && stack.is_empty() {
            return Err(err_at(
                ErrorCode::CoreSyntax,
                pos,
                pos + 1,
                "trailing input",
            ));
        }
        if nodes.len() == max_nodes {
            return Err(err_at(
                ErrorCode::CoreTextLimit,
                pos,
                pos,
                "too many Core text nodes",
            ));
        }
        let id = nodes.len() as u32;
        let start = pos as u32;
        let b = bytes[pos];
        if b == b'(' {
            if stack.len() == max_depth {
                return Err(err_at(
                    ErrorCode::NestedTooDeeply,
                    pos,
                    pos + 1,
                    "Core text nests too deeply",
                ));
            }
            nodes.push(Sexp {
                start,
                end: start,
                kind: SexpKind::Node(Vec::new()),
            });
            if let Some(&parent) = stack.last()
                && let SexpKind::Node(ref mut children) = nodes[parent as usize].kind
            {
                children.push(id);
            } else {
                root = Some(id);
            }
            stack.push(id);
            pos += 1;
        } else if b == b'"' {
            let text = read_string(input, &mut pos)?;
            nodes.push(Sexp {
                start,
                end: pos as u32,
                kind: SexpKind::Str(text),
            });
            if let Some(&parent) = stack.last()
                && let SexpKind::Node(ref mut children) = nodes[parent as usize].kind
            {
                children.push(id);
            } else {
                root = Some(id);
            }
        } else {
            let atom_start = pos;
            while pos < bytes.len() && !is_boundary(bytes[pos]) {
                pos += 1;
            }
            nodes.push(Sexp {
                start,
                end: pos as u32,
                kind: SexpKind::Atom(atom_start, pos),
            });
            if let Some(&parent) = stack.last()
                && let SexpKind::Node(ref mut children) = nodes[parent as usize].kind
            {
                children.push(id);
            } else {
                root = Some(id);
            }
        }
    }

    if !stack.is_empty() {
        return Err(err_at(
            ErrorCode::CoreSyntax,
            pos,
            pos,
            "expected complete S-expression",
        ));
    }
    let Some(root_id) = root else {
        return Err(err_at(
            ErrorCode::CoreSyntax,
            pos,
            pos,
            "expected complete S-expression",
        ));
    };
    Ok((SexpPool { input, nodes }, root_id))
}

struct Decoder<'a> {
    pool: &'a SexpPool<'a>,
    arena: CoreArena,
}

impl<'a> Decoder<'a> {
    fn new(pool: &'a SexpPool<'a>) -> Self {
        Self {
            pool,
            arena: CoreArena::new(),
        }
    }

    fn check_depth(&self, id: u32, depth: usize) -> PResult<()> {
        if depth > MO_LIMIT_CORE_DEPTH as usize {
            return Err(self.pool.err_node(
                id,
                ErrorCode::NestedTooDeeply,
                "Core text nests too deeply",
            ));
        }
        Ok(())
    }

    fn open_tagged(&self, id: u32, depth: usize) -> PResult<(&'a str, &'a [u32])> {
        self.check_depth(id, depth)?;
        let children = self.pool.expect_node(id, "expected constructor list")?;
        let Some(&head) = children.first() else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreConstructor,
                "unknown Core constructor",
            ));
        };
        let Some(tag) = self.pool.atom_str(head) else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreConstructor,
                "unknown Core constructor",
            ));
        };
        Ok((tag, &children[1..]))
    }

    fn open_record(
        &self,
        id: u32,
        expected_tag: &str,
        arity: usize,
        depth: usize,
    ) -> PResult<&'a [u32]> {
        let (tag, args) = self.open_tagged(id, depth)?;
        if tag != expected_tag {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreConstructor,
                "unknown Core constructor",
            ));
        }
        if args.len() != arity {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreArity,
                "wrong Core constructor arity",
            ));
        }
        Ok(args)
    }

    fn open_untagged(&self, id: u32, arity: usize, depth: usize) -> PResult<&'a [u32]> {
        self.check_depth(id, depth)?;
        let children = self.pool.expect_node(id, "expected constructor list")?;
        if children.len() != arity {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreArity,
                "wrong Core constructor arity",
            ));
        }
        Ok(children)
    }

    fn open_list(&self, id: u32, depth: usize) -> PResult<&'a [u32]> {
        self.check_depth(id, depth)?;
        self.pool.expect_node(id, "expected list wrapper")
    }

    fn expect_arity(&self, id: u32, args: &[u32], expected: usize) -> PResult<()> {
        if args.len() != expected {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreArity,
                "wrong Core constructor arity",
            ));
        }
        Ok(())
    }

    fn decode_integer(&self, id: u32) -> PResult<CoreInteger> {
        let Some(raw) = self.pool.atom_str(id) else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreNumber,
                "expected decimal whole number",
            ));
        };
        CoreInteger::parse_decimal(raw).ok_or_else(|| {
            self.pool
                .err_node(id, ErrorCode::CoreNumber, "expected decimal digits")
        })
    }

    fn decode_natural(&self, id: u32) -> PResult<CoreNatural> {
        let Some(raw) = self.pool.atom_str(id) else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreNumber,
                "expected decimal whole number",
            ));
        };
        let int = CoreInteger::parse_decimal(raw).ok_or_else(|| {
            self.pool
                .err_node(id, ErrorCode::CoreNumber, "expected decimal digits")
        })?;
        if int.negative {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreNumber,
                "expected nonnegative whole number",
            ));
        }
        Ok(CoreNatural { digits: int.digits })
    }

    fn decode_u32(&self, id: u32) -> PResult<u32> {
        let nat = self.decode_natural(id)?;
        nat.digits.parse::<u32>().map_err(|_| {
            self.pool
                .err_node(id, ErrorCode::CoreNumber, "metadata index exceeds u32")
        })
    }

    fn decode_bits(&self, id: u32) -> PResult<u64> {
        let Some(raw) = self.pool.atom_str(id) else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreNumber,
                "expected 0x and 16 hex digits",
            ));
        };
        let bytes = raw.as_bytes();
        if bytes.len() != 18 || &bytes[..2] != b"0x" {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreNumber,
                "expected 0x and 16 hex digits",
            ));
        }
        let mut bits = 0u64;
        for &b in &bytes[2..] {
            let Some(d) = hex_digit(b) else {
                return Err(self.pool.err_node(
                    id,
                    ErrorCode::CoreNumber,
                    "invalid Float hexadecimal digit",
                ));
            };
            bits = (bits << 4) | u64::from(d);
        }
        Ok(bits)
    }

    fn decode_bool(&self, id: u32) -> PResult<bool> {
        if self.pool.atom_is(id, "true") {
            Ok(true)
        } else if self.pool.atom_is(id, "false") {
            Ok(false)
        } else {
            Err(self
                .pool
                .err_node(id, ErrorCode::CoreField, "expected true or false"))
        }
    }

    fn decode_char(&self, id: u32) -> PResult<char> {
        let SexpKind::Str(ref s) = self.pool.get(id).kind else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreCharacter,
                "expected exactly one Unicode scalar",
            ));
        };
        let mut chars = s.chars();
        let Some(ch) = chars.next() else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreCharacter,
                "expected exactly one Unicode scalar",
            ));
        };
        if chars.next().is_some() {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreCharacter,
                "expected exactly one Unicode scalar",
            ));
        }
        Ok(ch)
    }

    fn decode_string_list(&self, id: u32, depth: usize) -> PResult<Vec<String>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            out.push(self.pool.expect_string(child)?);
        }
        Ok(out)
    }

    fn decode_u32_list(&self, id: u32, depth: usize) -> PResult<Vec<u32>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            out.push(self.decode_u32(child)?);
        }
        Ok(out)
    }

    fn decode_integer_list(&self, id: u32, depth: usize) -> PResult<Vec<CoreInteger>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            out.push(self.decode_integer(child)?);
        }
        Ok(out)
    }

    fn decode_string_pairs(&self, id: u32, depth: usize) -> PResult<Vec<(String, String)>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            let pair = self.open_untagged(child, 2, depth + 1)?;
            out.push((
                self.pool.expect_string(pair[0])?,
                self.pool.expect_string(pair[1])?,
            ));
        }
        Ok(out)
    }

    fn decode_cap(&self, id: u32, depth: usize) -> PResult<Cap> {
        let (tag, args) = self.open_tagged(id, depth)?;
        let Some(cap) = Cap::from_wire(tag) else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreConstructor,
                "unknown Core constructor",
            ));
        };
        self.expect_arity(id, args, 0)?;
        Ok(cap)
    }

    fn decode_ty(&mut self, root_id: u32, root_depth: usize) -> PResult<TyId> {
        enum TyTask {
            Enter { id: u32, depth: usize },
            BuildList,
            BuildProcess(fn(TyId) -> Ty),
            BuildSet,
            BuildOption,
            BuildMap,
            BuildResult,
            BuildTuple { count: usize },
            BuildFn { param_count: usize },
        }

        let mut tasks: Vec<TyTask> = vec![TyTask::Enter {
            id: root_id,
            depth: root_depth,
        }];
        let mut results: Vec<TyId> = Vec::new();

        while let Some(task) = tasks.pop() {
            match task {
                TyTask::Enter { id, depth } => {
                    let (tag, args) = self.open_tagged(id, depth)?;
                    let nullary = match tag {
                        "int" => Some(Ty::Int),
                        "bigInt" => Some(Ty::BigInt),
                        "byte" => Some(Ty::Byte),
                        "decimal" => Some(Ty::Decimal),
                        "float" => Some(Ty::Float),
                        "bool" => Some(Ty::Bool),
                        "char" => Some(Ty::Char),
                        "text" => Some(Ty::Text),
                        "bytes" => Some(Ty::Bytes),
                        "unit" => Some(Ty::Unit),
                        "range" => Some(Ty::Range),
                        "time" => Some(Ty::Time),
                        "duration" => Some(Ty::Duration),
                        "ordering" => Some(Ty::Ordering),
                        "fileError" => Some(Ty::FileError),
                        "entry" => Some(Ty::Entry),
                        "entryKind" => Some(Ty::EntryKind),
                        "simulation" => Some(Ty::Simulation),
                        "simulationError" => Some(Ty::SimulationError),
                        "networkError" => Some(Ty::NetworkError),
                        "sqliteValue" => Some(Ty::SqliteValue),
                        "sqliteRows" => Some(Ty::SqliteRows),
                        "sendError" => Some(Ty::SendError),
                        "receiveError" => Some(Ty::ReceiveError),
                        "spawnError" => Some(Ty::SpawnError),
                        "processError" => Some(Ty::ProcessError),
                        "swapError" => Some(Ty::SwapError),
                        "exitReason" => Some(Ty::ExitReason),
                        "spawnOptions" => Some(Ty::SpawnOptions),
                        "httpServerError" => Some(Ty::HttpServerError),
                        "httpWsMessage" => Some(Ty::HttpWsMessage),
                        "sqliteError" => Some(Ty::SqliteError),
                        other => mo_def::stdlib_types::StdlibTypeId::by_wire_name(other)
                            .map(|spec| Ty::Stdlib(spec.id)),
                    };
                    if let Some(ty) = nullary {
                        self.expect_arity(id, args, 0)?;
                        results.push(self.arena.alloc_ty(ty));
                        continue;
                    }
                    match tag {
                        "data" => {
                            self.expect_arity(id, args, 1)?;
                            let name = self.pool.expect_string(args[0])?;
                            results.push(self.arena.alloc_ty(Ty::Data(name)));
                        }
                        "cap" => {
                            self.expect_arity(id, args, 1)?;
                            let cap = self.decode_cap(args[0], depth + 1)?;
                            results.push(self.arena.alloc_ty(Ty::Cap(cap)));
                        }
                        "pid" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(TyTask::BuildProcess(Ty::Pid));
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "mailbox" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(TyTask::BuildProcess(Ty::Mailbox));
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "inboxItem" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(TyTask::BuildProcess(Ty::InboxItem));
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "list" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(TyTask::BuildList);
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "set" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(TyTask::BuildSet);
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "option" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(TyTask::BuildOption);
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "map" => {
                            self.expect_arity(id, args, 2)?;
                            tasks.push(TyTask::BuildMap);
                            tasks.push(TyTask::Enter {
                                id: args[1],
                                depth: depth + 1,
                            });
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "result" => {
                            self.expect_arity(id, args, 2)?;
                            tasks.push(TyTask::BuildResult);
                            tasks.push(TyTask::Enter {
                                id: args[1],
                                depth: depth + 1,
                            });
                            tasks.push(TyTask::Enter {
                                id: args[0],
                                depth: depth + 1,
                            });
                        }
                        "tuple" => {
                            self.expect_arity(id, args, 1)?;
                            let items = self.open_list(args[0], depth + 1)?;
                            tasks.push(TyTask::BuildTuple { count: items.len() });
                            for &elem in items.iter().rev() {
                                tasks.push(TyTask::Enter {
                                    id: elem,
                                    depth: depth + 2,
                                });
                            }
                        }
                        "fn" => {
                            self.expect_arity(id, args, 2)?;
                            let params = self.open_list(args[0], depth + 1)?;
                            tasks.push(TyTask::BuildFn {
                                param_count: params.len(),
                            });
                            tasks.push(TyTask::Enter {
                                id: args[1],
                                depth: depth + 1,
                            });
                            for &p in params.iter().rev() {
                                tasks.push(TyTask::Enter {
                                    id: p,
                                    depth: depth + 2,
                                });
                            }
                        }
                        _ => {
                            return Err(self.pool.err_node(
                                id,
                                ErrorCode::CoreConstructor,
                                "unknown Core constructor",
                            ));
                        }
                    }
                }
                TyTask::BuildProcess(build) => {
                    let elem = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_ty(build(elem)));
                }
                TyTask::BuildList => {
                    let elem = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_ty(Ty::List(elem)));
                }
                TyTask::BuildSet => {
                    let elem = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_ty(Ty::Set(elem)));
                }
                TyTask::BuildOption => {
                    let elem = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_ty(Ty::Option(elem)));
                }
                TyTask::BuildMap => {
                    let value = pop_item(&mut results, root_id)?;
                    let key = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_ty(Ty::Map { key, value }));
                }
                TyTask::BuildResult => {
                    let err = pop_item(&mut results, root_id)?;
                    let ok = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_ty(Ty::Result { ok, err }));
                }
                TyTask::BuildTuple { count } => {
                    let start = results.len().saturating_sub(count);
                    let elems = results.split_off(start);
                    results.push(self.arena.alloc_ty(Ty::Tuple(elems)));
                }
                TyTask::BuildFn { param_count } => {
                    let ret = pop_item(&mut results, root_id)?;
                    let start = results.len().saturating_sub(param_count);
                    let params = results.split_off(start);
                    results.push(self.arena.alloc_ty(Ty::Fn { params, ret }));
                }
            }
        }
        pop_item(&mut results, root_id)
    }

    fn decode_ty_list(&mut self, id: u32, depth: usize) -> PResult<Vec<TyId>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            out.push(self.decode_ty(child, depth + 1)?);
        }
        Ok(out)
    }

    fn decode_params(&mut self, id: u32, depth: usize) -> PResult<Vec<Param>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            let fields = self.open_untagged(child, 2, depth + 1)?;
            let name = self.pool.expect_string(fields[0])?;
            let ty = self.decode_ty(fields[1], depth + 2)?;
            out.push(Param { name, ty });
        }
        Ok(out)
    }

    fn decode_lit(&self, id: u32, depth: usize) -> PResult<Lit> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "int" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Int(self.decode_integer(args[0])?))
            }
            "bigInt" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::BigInt(self.decode_integer(args[0])?))
            }
            "byte" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Byte(self.decode_integer(args[0])?))
            }
            "decimal" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Decimal(self.decode_integer(args[0])?))
            }
            "float" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Float(self.decode_bits(args[0])?))
            }
            "bool" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Bool(self.decode_bool(args[0])?))
            }
            "char" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Char(self.decode_char(args[0])?))
            }
            "text" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Text(self.pool.expect_string(args[0])?))
            }
            "bytes" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Bytes(self.decode_integer_list(args[0], depth + 1)?))
            }
            "unit" => {
                self.expect_arity(id, args, 0)?;
                Ok(Lit::Unit)
            }
            "time" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Time(self.decode_integer(args[0])?))
            }
            "duration" => {
                self.expect_arity(id, args, 1)?;
                Ok(Lit::Duration(self.decode_integer(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_nullary_op<T>(
        &self,
        id: u32,
        depth: usize,
        lookup: fn(&str) -> Option<T>,
    ) -> PResult<T> {
        let (tag, args) = self.open_tagged(id, depth)?;
        let Some(op) = lookup(tag) else {
            return Err(self.pool.err_node(
                id,
                ErrorCode::CoreConstructor,
                "unknown Core constructor",
            ));
        };
        self.expect_arity(id, args, 0)?;
        Ok(op)
    }

    fn decode_prim(&mut self, id: u32, depth: usize) -> PResult<Prim> {
        let (tag, args) = self.open_tagged(id, depth)?;
        let child_depth = depth + 1;
        match tag {
            "int" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Int(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreIntOp::from_wire_name,
                )?))
            }
            "big" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Big(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreBigOp::from_wire_name,
                )?))
            }
            "byte" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Byte(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreByteOp::from_wire_name,
                )?))
            }
            "dec" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Dec(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreDecOp::from_wire_name,
                )?))
            }
            "float" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Float(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreFloatOp::from_wire_name,
                )?))
            }
            "not" => {
                self.expect_arity(id, args, 0)?;
                Ok(Prim::Not)
            }
            "cmp" => {
                self.expect_arity(id, args, 2)?;
                let base =
                    self.decode_nullary_op(args[0], child_depth, CoreBase::from_wire_name)?;
                let op = self.decode_nullary_op(args[1], child_depth, CoreCmpOp::from_wire_name)?;
                Ok(Prim::Cmp { base, op })
            }
            "char" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Char(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreCharOp::from_wire_name,
                )?))
            }
            "text" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Text(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreTextOp::from_wire_name,
                )?))
            }
            "bytes" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Bytes(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreBytesOp::from_wire_name,
                )?))
            }
            "range" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Range(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreRangeOp::from_wire_name,
                )?))
            }
            "unicode16" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Unicode16(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreUnicodeOp::from_wire_name,
                )?))
            }
            "crypto" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Crypto(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreCryptoOp::from_wire_name,
                )?))
            }
            "regex" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Regex(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreRegexOp::from_wire_name,
                )?))
            }
            "compress" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Compress(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreCompressOp::from_wire_name,
                )?))
            }
            "tz" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Tz(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreTzOp::from_wire_name,
                )?))
            }
            "json" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Json(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreJsonOp::from_wire_name,
                )?))
            }
            "sim" => {
                self.expect_arity(id, args, 1)?;
                let (stag, sargs) = self.open_tagged(args[0], child_depth)?;
                let op = match stag {
                    "start" => {
                        self.expect_arity(args[0], sargs, 1)?;
                        SimOp::Start {
                            descriptor: self.decode_natural(sargs[0])?,
                        }
                    }
                    "send" => {
                        self.expect_arity(args[0], sargs, 4)?;
                        let descriptor = self.decode_natural(sargs[0])?;
                        let tool = self.decode_natural(sargs[1])?;
                        let arguments = self.decode_ty_list(sargs[2], child_depth + 1)?;
                        let result = self.decode_ty(sargs[3], child_depth + 1)?;
                        SimOp::Send {
                            descriptor,
                            tool,
                            arguments,
                            result,
                        }
                    }
                    "advance" => {
                        self.expect_arity(args[0], sargs, 0)?;
                        SimOp::Advance
                    }
                    "crash" => {
                        self.expect_arity(args[0], sargs, 0)?;
                        SimOp::Crash
                    }
                    "restart" => {
                        self.expect_arity(args[0], sargs, 0)?;
                        SimOp::Restart
                    }
                    _ => {
                        return Err(self.pool.err_node(
                            args[0],
                            ErrorCode::CoreConstructor,
                            "unknown Core constructor",
                        ));
                    }
                };
                Ok(Prim::Sim(op))
            }
            "time" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Time(self.decode_nullary_op(
                    args[0],
                    child_depth,
                    CoreTimeOp::from_wire_name,
                )?))
            }
            "list" => {
                self.expect_arity(id, args, 2)?;
                let ty = self.decode_ty(args[0], child_depth)?;
                let (ltag, largs) = self.open_tagged(args[1], child_depth)?;
                let op = if ltag == "lit" {
                    self.expect_arity(args[1], largs, 1)?;
                    ListOp::Lit(self.decode_natural(largs[0])?)
                } else if ltag == "zip" {
                    self.expect_arity(args[1], largs, 1)?;
                    ListOp::Zip(self.decode_ty(largs[0], child_depth + 1)?)
                } else if let Some(n) = CoreListNullaryOp::from_wire_name(ltag) {
                    self.expect_arity(args[1], largs, 0)?;
                    ListOp::Nullary(n)
                } else {
                    return Err(self.pool.err_node(
                        args[1],
                        ErrorCode::CoreConstructor,
                        "unknown Core constructor",
                    ));
                };
                Ok(Prim::List { ty, op })
            }
            "map" => {
                self.expect_arity(id, args, 3)?;
                let key = self.decode_ty(args[0], child_depth)?;
                let value = self.decode_ty(args[1], child_depth)?;
                let (mtag, margs) = self.open_tagged(args[2], child_depth)?;
                let op = if mtag == "lit" {
                    self.expect_arity(args[2], margs, 1)?;
                    MapOp::Lit(self.decode_natural(margs[0])?)
                } else if let Some(n) = CoreMapNullaryOp::from_wire_name(mtag) {
                    self.expect_arity(args[2], margs, 0)?;
                    MapOp::Nullary(n)
                } else {
                    return Err(self.pool.err_node(
                        args[2],
                        ErrorCode::CoreConstructor,
                        "unknown Core constructor",
                    ));
                };
                Ok(Prim::Map { key, value, op })
            }
            "set" => {
                self.expect_arity(id, args, 2)?;
                let ty = self.decode_ty(args[0], child_depth)?;
                let op = self.decode_nullary_op(args[1], child_depth, CoreSetOp::from_wire_name)?;
                Ok(Prim::Set { ty, op })
            }
            "eq" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Eq(self.decode_ty(args[0], child_depth)?))
            }
            "structural" => {
                self.expect_arity(id, args, 1)?;
                Ok(Prim::Structural(self.decode_ty(args[0], child_depth)?))
            }
            "io" => {
                self.expect_arity(id, args, 1)?;
                let (itag, iargs) = self.open_tagged(args[0], child_depth)?;
                let op = match itag {
                    "readText" => {
                        self.expect_arity(args[0], iargs, 1)?;
                        IoOp::ReadText {
                            ro: self.decode_bool(iargs[0])?,
                        }
                    }
                    "readBytes" => {
                        self.expect_arity(args[0], iargs, 1)?;
                        IoOp::ReadBytes {
                            ro: self.decode_bool(iargs[0])?,
                        }
                    }
                    "list" => {
                        self.expect_arity(args[0], iargs, 1)?;
                        IoOp::List {
                            ro: self.decode_bool(iargs[0])?,
                        }
                    }
                    "entries" => {
                        self.expect_arity(args[0], iargs, 1)?;
                        IoOp::Entries {
                            ro: self.decode_bool(iargs[0])?,
                        }
                    }
                    "exists" => {
                        self.expect_arity(args[0], iargs, 1)?;
                        IoOp::Exists {
                            ro: self.decode_bool(iargs[0])?,
                        }
                    }
                    "within" => {
                        self.expect_arity(args[0], iargs, 1)?;
                        IoOp::Within {
                            ro: self.decode_bool(iargs[0])?,
                        }
                    }
                    "mailboxSwap" => {
                        self.expect_arity(args[0], iargs, 2)?;
                        let msg_ty = self.decode_ty(iargs[0], child_depth + 1)?;
                        let state_ty = self.decode_ty(iargs[1], child_depth + 1)?;
                        IoOp::ProcessSwap(msg_ty, state_ty)
                    }
                    other => {
                        if let Some(op) = mo_def::core_ops::CoreProcessOp::from_wire_name(other) {
                            self.expect_arity(args[0], iargs, 1)?;
                            let ty = self.decode_ty(iargs[0], child_depth + 1)?;
                            return Ok(Prim::Io(IoOp::Process(op, ty)));
                        }
                        let Some(n) = CoreIoNullaryOp::from_wire_name(other) else {
                            return Err(self.pool.err_node(
                                args[0],
                                ErrorCode::CoreConstructor,
                                "unknown Core constructor",
                            ));
                        };
                        self.expect_arity(args[0], iargs, 0)?;
                        IoOp::Nullary(n)
                    }
                };
                Ok(Prim::Io(op))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_expr(&mut self, root_id: u32, root_depth: usize) -> PResult<ExprId> {
        enum ExprTask {
            Enter { id: u32, depth: usize },
            BuildLet { name: String },
            BuildLam { params: Vec<Param> },
            BuildApp { argc: usize },
            BuildCall { name: String, argc: usize },
            BuildTuple { count: usize },
            BuildProj { index: CoreNatural },
            BuildCon { ty: TyId, ctor: String, argc: usize },
            BuildCase { headers: Vec<(String, Vec<String>)> },
            BuildIf,
            BuildPrim { prim: Prim, argc: usize },
            BuildStopExpr,
            BuildFail,
            BuildJoin { name: String, params: Vec<Param> },
            BuildJump { name: String, argc: usize },
        }

        let mut tasks = vec![ExprTask::Enter {
            id: root_id,
            depth: root_depth,
        }];
        let mut results: Vec<ExprId> = Vec::new();

        while let Some(task) = tasks.pop() {
            match task {
                ExprTask::Enter { id, depth } => {
                    let (tag, args) = self.open_tagged(id, depth)?;
                    let cd = depth + 1;
                    match tag {
                        "lit" => {
                            self.expect_arity(id, args, 1)?;
                            let lit = self.decode_lit(args[0], cd)?;
                            results.push(self.arena.alloc_expr(Expr::Lit(lit)));
                        }
                        "var" => {
                            self.expect_arity(id, args, 1)?;
                            let name = self.pool.expect_string(args[0])?;
                            results.push(self.arena.alloc_expr(Expr::Var(name)));
                        }
                        "global" => {
                            self.expect_arity(id, args, 1)?;
                            let name = self.pool.expect_string(args[0])?;
                            results.push(self.arena.alloc_expr(Expr::Global(name)));
                        }
                        "let_" => {
                            self.expect_arity(id, args, 3)?;
                            let name = self.pool.expect_string(args[0])?;
                            tasks.push(ExprTask::BuildLet { name });
                            tasks.push(ExprTask::Enter {
                                id: args[2],
                                depth: cd,
                            });
                            tasks.push(ExprTask::Enter {
                                id: args[1],
                                depth: cd,
                            });
                        }
                        "lam" => {
                            self.expect_arity(id, args, 2)?;
                            let params = self.decode_params(args[0], cd)?;
                            tasks.push(ExprTask::BuildLam { params });
                            tasks.push(ExprTask::Enter {
                                id: args[1],
                                depth: cd,
                            });
                        }
                        "app" => {
                            self.expect_arity(id, args, 2)?;
                            let call_args = self.open_list(args[1], cd)?;
                            tasks.push(ExprTask::BuildApp {
                                argc: call_args.len(),
                            });
                            for &a in call_args.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: a,
                                    depth: cd + 1,
                                });
                            }
                            tasks.push(ExprTask::Enter {
                                id: args[0],
                                depth: cd,
                            });
                        }
                        "call" => {
                            self.expect_arity(id, args, 2)?;
                            let name = self.pool.expect_string(args[0])?;
                            let call_args = self.open_list(args[1], cd)?;
                            tasks.push(ExprTask::BuildCall {
                                name,
                                argc: call_args.len(),
                            });
                            for &a in call_args.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: a,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "tuple" => {
                            self.expect_arity(id, args, 1)?;
                            let elems = self.open_list(args[0], cd)?;
                            tasks.push(ExprTask::BuildTuple { count: elems.len() });
                            for &e in elems.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: e,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "proj" => {
                            self.expect_arity(id, args, 2)?;
                            let index = self.decode_natural(args[1])?;
                            tasks.push(ExprTask::BuildProj { index });
                            tasks.push(ExprTask::Enter {
                                id: args[0],
                                depth: cd,
                            });
                        }
                        "con" => {
                            self.expect_arity(id, args, 3)?;
                            let ty = self.decode_ty(args[0], cd)?;
                            let ctor = self.pool.expect_string(args[1])?;
                            let con_args = self.open_list(args[2], cd)?;
                            tasks.push(ExprTask::BuildCon {
                                ty,
                                ctor,
                                argc: con_args.len(),
                            });
                            for &a in con_args.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: a,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "case_" => {
                            self.expect_arity(id, args, 2)?;
                            let arm_nodes = self.open_list(args[1], cd)?;
                            let mut headers = Vec::with_capacity(arm_nodes.len());
                            let mut arm_bodies = Vec::with_capacity(arm_nodes.len());
                            for &arm_node in arm_nodes {
                                let fields = self.open_untagged(arm_node, 3, cd + 1)?;
                                let ctor = self.pool.expect_string(fields[0])?;
                                let names = self.decode_string_list(fields[1], cd + 2)?;
                                headers.push((ctor, names));
                                arm_bodies.push(fields[2]);
                            }
                            tasks.push(ExprTask::BuildCase { headers });
                            for &body_id in arm_bodies.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: body_id,
                                    depth: cd + 2,
                                });
                            }
                            tasks.push(ExprTask::Enter {
                                id: args[0],
                                depth: cd,
                            });
                        }
                        "if_" => {
                            self.expect_arity(id, args, 3)?;
                            tasks.push(ExprTask::BuildIf);
                            tasks.push(ExprTask::Enter {
                                id: args[2],
                                depth: cd,
                            });
                            tasks.push(ExprTask::Enter {
                                id: args[1],
                                depth: cd,
                            });
                            tasks.push(ExprTask::Enter {
                                id: args[0],
                                depth: cd,
                            });
                        }
                        "prim" => {
                            self.expect_arity(id, args, 2)?;
                            let prim = self.decode_prim(args[0], cd)?;
                            let prim_args = self.open_list(args[1], cd)?;
                            tasks.push(ExprTask::BuildPrim {
                                prim,
                                argc: prim_args.len(),
                            });
                            for &a in prim_args.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: a,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "stop" => {
                            self.expect_arity(id, args, 1)?;
                            let msg = self.pool.expect_string(args[0])?;
                            results.push(self.arena.alloc_expr(Expr::Stop(msg)));
                        }
                        "stopExpr" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(ExprTask::BuildStopExpr);
                            tasks.push(ExprTask::Enter {
                                id: args[0],
                                depth: cd,
                            });
                        }
                        "fail" => {
                            self.expect_arity(id, args, 1)?;
                            tasks.push(ExprTask::BuildFail);
                            tasks.push(ExprTask::Enter {
                                id: args[0],
                                depth: cd,
                            });
                        }
                        "join" => {
                            self.expect_arity(id, args, 4)?;
                            let name = self.pool.expect_string(args[0])?;
                            let params = self.decode_params(args[1], cd)?;
                            tasks.push(ExprTask::BuildJoin { name, params });
                            tasks.push(ExprTask::Enter {
                                id: args[3],
                                depth: cd,
                            });
                            tasks.push(ExprTask::Enter {
                                id: args[2],
                                depth: cd,
                            });
                        }
                        "jump" => {
                            self.expect_arity(id, args, 2)?;
                            let name = self.pool.expect_string(args[0])?;
                            let jump_args = self.open_list(args[1], cd)?;
                            tasks.push(ExprTask::BuildJump {
                                name,
                                argc: jump_args.len(),
                            });
                            for &a in jump_args.iter().rev() {
                                tasks.push(ExprTask::Enter {
                                    id: a,
                                    depth: cd + 1,
                                });
                            }
                        }
                        _ => {
                            return Err(self.pool.err_node(
                                id,
                                ErrorCode::CoreConstructor,
                                "unknown Core constructor",
                            ));
                        }
                    }
                }
                ExprTask::BuildLet { name } => {
                    let body = pop_item(&mut results, root_id)?;
                    let bound = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::Let { name, bound, body }));
                }
                ExprTask::BuildLam { params } => {
                    let body = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::Lam { params, body }));
                }
                ExprTask::BuildApp { argc } => {
                    let start = results.len().saturating_sub(argc);
                    let args = results.split_off(start);
                    let func = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::App { func, args }));
                }
                ExprTask::BuildCall { name, argc } => {
                    let start = results.len().saturating_sub(argc);
                    let args = results.split_off(start);
                    results.push(self.arena.alloc_expr(Expr::Call { name, args }));
                }
                ExprTask::BuildTuple { count } => {
                    let start = results.len().saturating_sub(count);
                    let elems = results.split_off(start);
                    results.push(self.arena.alloc_expr(Expr::Tuple(elems)));
                }
                ExprTask::BuildProj { index } => {
                    let expr = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::Proj { expr, index }));
                }
                ExprTask::BuildCon { ty, ctor, argc } => {
                    let start = results.len().saturating_sub(argc);
                    let args = results.split_off(start);
                    results.push(self.arena.alloc_expr(Expr::Con { ty, ctor, args }));
                }
                ExprTask::BuildCase { headers } => {
                    let start = results.len().saturating_sub(headers.len());
                    let bodies = results.split_off(start);
                    let expr = pop_item(&mut results, root_id)?;
                    let arms = headers
                        .into_iter()
                        .zip(bodies)
                        .map(|((ctor, names), body)| Arm { ctor, names, body })
                        .collect();
                    results.push(self.arena.alloc_expr(Expr::Case { expr, arms }));
                }
                ExprTask::BuildIf => {
                    let else_ = pop_item(&mut results, root_id)?;
                    let then_ = pop_item(&mut results, root_id)?;
                    let cond = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::If { cond, then_, else_ }));
                }
                ExprTask::BuildPrim { prim, argc } => {
                    let start = results.len().saturating_sub(argc);
                    let args = results.split_off(start);
                    results.push(self.arena.alloc_expr(Expr::Prim { prim, args }));
                }
                ExprTask::BuildStopExpr => {
                    let inner = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::StopExpr(inner)));
                }
                ExprTask::BuildFail => {
                    let inner = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::Fail(inner)));
                }
                ExprTask::BuildJoin { name, params } => {
                    let rest = pop_item(&mut results, root_id)?;
                    let body = pop_item(&mut results, root_id)?;
                    results.push(self.arena.alloc_expr(Expr::Join {
                        name,
                        params,
                        body,
                        rest,
                    }));
                }
                ExprTask::BuildJump { name, argc } => {
                    let start = results.len().saturating_sub(argc);
                    let args = results.split_off(start);
                    results.push(self.arena.alloc_expr(Expr::Jump { name, args }));
                }
            }
        }
        pop_item(&mut results, root_id)
    }

    fn decode_opt_span(&self, id: u32, depth: usize) -> PResult<Option<Span>> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "none" => {
                self.expect_arity(id, args, 0)?;
                Ok(None)
            }
            "some" => {
                self.expect_arity(id, args, 1)?;
                let fields = self.open_record(args[0], "SourceSpan", 3, depth + 1)?;
                Ok(Some(Span::new(
                    self.decode_u32(fields[0])?,
                    self.decode_u32(fields[1])?,
                    self.decode_u32(fields[2])?,
                )))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_opt_string(&self, id: u32, depth: usize) -> PResult<Option<String>> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "none" => {
                self.expect_arity(id, args, 0)?;
                Ok(None)
            }
            "some" => {
                self.expect_arity(id, args, 1)?;
                Ok(Some(self.pool.expect_string(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_opt_u32(&self, id: u32, depth: usize) -> PResult<Option<u32>> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "none" => {
                self.expect_arity(id, args, 0)?;
                Ok(None)
            }
            "some" => {
                self.expect_arity(id, args, 1)?;
                Ok(Some(self.decode_u32(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_opt_bool(&self, id: u32, depth: usize) -> PResult<Option<bool>> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "none" => {
                self.expect_arity(id, args, 0)?;
                Ok(None)
            }
            "some" => {
                self.expect_arity(id, args, 1)?;
                Ok(Some(self.decode_bool(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_opt_natural(&self, id: u32, depth: usize) -> PResult<Option<CoreNatural>> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "none" => {
                self.expect_arity(id, args, 0)?;
                Ok(None)
            }
            "some" => {
                self.expect_arity(id, args, 1)?;
                Ok(Some(self.decode_natural(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_body_meta(&self, id: u32, depth: usize) -> PResult<BodyMeta> {
        let fields = self.open_record(id, "BodyMeta", 4, depth)?;
        let span_nodes = self.open_list(fields[0], depth + 1)?;
        let mut spans = Vec::with_capacity(span_nodes.len());
        for &n in span_nodes {
            spans.push(self.decode_opt_span(n, depth + 2)?);
        }
        let param_nodes = self.open_list(fields[1], depth + 1)?;
        let mut params = Vec::with_capacity(param_nodes.len());
        for &n in param_nodes {
            params.push(self.decode_opt_string(n, depth + 2)?);
        }
        let bind_nodes = self.open_list(fields[2], depth + 1)?;
        let mut bindings = Vec::with_capacity(bind_nodes.len());
        for &n in bind_nodes {
            let bf = self.open_record(n, "BindingMeta", 3, depth + 2)?;
            bindings.push(BindingMeta {
                node: self.decode_u32(bf[0])?,
                slot: self.decode_u32(bf[1])?,
                name: self.pool.expect_string(bf[2])?,
            });
        }
        let clos_nodes = self.open_list(fields[3], depth + 1)?;
        let mut closures = Vec::with_capacity(clos_nodes.len());
        for &n in clos_nodes {
            let cf = self.open_untagged(n, 2, depth + 2)?;
            closures.push(ClosureMeta {
                node: self.decode_u32(cf[0])?,
                name: self.pool.expect_string(cf[1])?,
            });
        }
        Ok(BodyMeta {
            spans,
            params,
            bindings,
            closures,
        })
    }

    fn decode_metadata(&self, id: u32, depth: usize) -> PResult<Metadata> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "noSource" => {
                self.expect_arity(id, args, 0)?;
                Ok(Metadata::NoSource)
            }
            "Metadata" => {
                self.expect_arity(id, args, 4)?;
                let files = self.decode_string_list(args[0], depth + 1)?;

                let mod_nodes = self.open_list(args[1], depth + 1)?;
                let mut modules = Vec::with_capacity(mod_nodes.len());
                for &mn in mod_nodes {
                    let mf = self.open_record(mn, "ModuleMeta", 6, depth + 2)?;
                    let name = self.pool.expect_string(mf[0])?;
                    let data = self.decode_u32_list(mf[1], depth + 3)?;
                    let funs = self.decode_u32_list(mf[2], depth + 3)?;
                    let consts = self.decode_u32_list(mf[3], depth + 3)?;
                    let exp_ty_nodes = self.open_list(mf[4], depth + 3)?;
                    let mut exposed_types = Vec::with_capacity(exp_ty_nodes.len());
                    for &et in exp_ty_nodes {
                        let ef = self.open_untagged(et, 2, depth + 4)?;
                        exposed_types.push(ExposedType {
                            index: self.decode_u32(ef[0])?,
                            contents_exposed: self.decode_bool(ef[1])?,
                        });
                    }
                    let exposed_funs = self.decode_u32_list(mf[5], depth + 3)?;
                    modules.push(ModuleMeta {
                        name,
                        data,
                        funs,
                        consts,
                        exposed_types,
                        exposed_funs,
                        allow: None,
                    });
                }

                let fun_nodes = self.open_list(args[2], depth + 1)?;
                let mut funs = Vec::with_capacity(fun_nodes.len());
                for &fn_node in fun_nodes {
                    let ff = self.open_record(fn_node, "FunMeta", 7, depth + 2)?;
                    let name = self.pool.expect_string(ff[0])?;
                    let span = self.decode_opt_span(ff[1], depth + 3)?;
                    let text = self.decode_opt_string(ff[2], depth + 3)?;
                    let body = self.decode_body_meta(ff[3], depth + 3)?;
                    let subject = self.decode_opt_u32(ff[4], depth + 3)?;
                    let allows = self.decode_opt_bool(ff[5], depth + 3)?;
                    let line_nodes = self.open_list(ff[6], depth + 3)?;
                    let mut lines = Vec::with_capacity(line_nodes.len());
                    for &ln in line_nodes {
                        let lf = self.open_record(ln, "SpecLine", 2, depth + 4)?;
                        lines.push(SpecLine {
                            span: self.decode_opt_span(lf[0], depth + 5)?,
                            text: self.pool.expect_string(lf[1])?,
                        });
                    }
                    funs.push(FnMeta {
                        name,
                        span,
                        text,
                        body,
                        subject,
                        allows,
                        lines,
                    });
                }

                let const_nodes = self.open_list(args[3], depth + 1)?;
                let mut consts = Vec::with_capacity(const_nodes.len());
                for &cn in const_nodes {
                    let cf = self.open_record(cn, "ConstMeta", 3, depth + 2)?;
                    consts.push(ConstMeta {
                        name: self.pool.expect_string(cf[0])?,
                        span: self.decode_opt_span(cf[1], depth + 3)?,
                        body: self.decode_body_meta(cf[2], depth + 3)?,
                    });
                }

                Ok(Metadata::Source(Box::new(SourceMetadata {
                    files,
                    file_bytes: Vec::new(),
                    modules,
                    funs,
                    consts,
                })))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_program(&mut self, id: u32, depth: usize) -> PResult<Program> {
        let fields = self.open_record(id, "Program", 5, depth)?;

        let data_nodes = self.open_list(fields[0], depth + 1)?;
        let mut data = Vec::with_capacity(data_nodes.len());
        for &dn in data_nodes {
            let df = self.open_record(dn, "DataDecl", 2, depth + 2)?;
            let name = self.pool.expect_string(df[0])?;
            let ctor_nodes = self.open_list(df[1], depth + 3)?;
            let mut ctors = Vec::with_capacity(ctor_nodes.len());
            for &cn in ctor_nodes {
                let cf = self.open_record(cn, "Ctor", 2, depth + 4)?;
                let cname = self.pool.expect_string(cf[0])?;
                let cfields = self.decode_params(cf[1], depth + 5)?;
                ctors.push(CtorDecl {
                    name: cname,
                    fields: cfields,
                });
            }
            data.push(DataDecl { name, ctors });
        }

        let fun_nodes = self.open_list(fields[1], depth + 1)?;
        let mut funs = Vec::with_capacity(fun_nodes.len());
        for &fn_node in fun_nodes {
            let ff = self.open_record(fn_node, "FunDecl", 7, depth + 2)?;
            let name = self.pool.expect_string(ff[0])?;
            let params = self.decode_params(ff[1], depth + 3)?;
            let ret = self.decode_ty(ff[2], depth + 3)?;
            let body = self.decode_expr(ff[3], depth + 3)?;
            let module = self.pool.expect_string(ff[4])?;
            let kind = self.decode_nullary_op(ff[5], depth + 3, FnKind::from_wire)?;
            let const_count = self.decode_natural(ff[6])?;
            funs.push(FnDecl {
                name,
                params,
                ret,
                body,
                module,
                kind,
                const_count,
            });
        }

        let const_nodes = self.open_list(fields[2], depth + 1)?;
        let mut consts = Vec::with_capacity(const_nodes.len());
        for &cn in const_nodes {
            let cf = self.open_record(cn, "ConstDecl", 3, depth + 2)?;
            let name = self.pool.expect_string(cf[0])?;
            let ty = self.decode_ty(cf[1], depth + 3)?;
            let body = self.decode_expr(cf[2], depth + 3)?;
            consts.push(ConstDecl { name, ty, body });
        }

        let entry = self.pool.expect_string(fields[3])?;
        let metadata = self.decode_metadata(fields[4], depth + 1)?;
        Ok(Program {
            data,
            funs,
            consts,
            entry,
            metadata,
        })
    }

    fn decode_value(&mut self, root_id: u32, root_depth: usize) -> PResult<ValueId> {
        enum ValTask {
            Enter {
                id: u32,
                depth: usize,
            },
            BuildTuple {
                count: usize,
            },
            BuildList {
                count: usize,
            },
            BuildSet {
                count: usize,
            },
            BuildMap {
                pairs: usize,
            },
            BuildCon {
                ctor: String,
                count: usize,
            },
            BuildClosure {
                env_names: Vec<String>,
                params: Vec<Param>,
                body: ExprId,
                const_names: Vec<String>,
            },
        }

        let mut tasks = vec![ValTask::Enter {
            id: root_id,
            depth: root_depth,
        }];
        let mut results: Vec<ValueId> = Vec::new();

        while let Some(task) = tasks.pop() {
            match task {
                ValTask::Enter { id, depth } => {
                    let (tag, args) = self.open_tagged(id, depth)?;
                    let cd = depth + 1;
                    match tag {
                        "int" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Int(self.decode_integer(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "bigInt" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::BigInt(self.decode_integer(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "byte" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Byte(self.decode_integer(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "decimal" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Decimal(self.decode_integer(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "float" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Float(self.decode_bits(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "bool" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Bool(self.decode_bool(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "char" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Char(self.decode_char(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "text" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Text(self.pool.expect_string(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "bytes" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Bytes(self.decode_integer_list(args[0], cd)?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "unit" => {
                            self.expect_arity(id, args, 0)?;
                            results.push(self.arena.alloc_value(Value::Unit));
                        }
                        "time" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Time(self.decode_integer(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "duration" => {
                            self.expect_arity(id, args, 1)?;
                            let v = Value::Duration(self.decode_integer(args[0])?);
                            results.push(self.arena.alloc_value(v));
                        }
                        "range" => {
                            self.expect_arity(id, args, 2)?;
                            let start = self.decode_integer(args[0])?;
                            let end = self.decode_integer(args[1])?;
                            results.push(self.arena.alloc_value(Value::Range { start, end }));
                        }
                        "tuple" => {
                            self.expect_arity(id, args, 1)?;
                            let elems = self.open_list(args[0], cd)?;
                            tasks.push(ValTask::BuildTuple { count: elems.len() });
                            for &e in elems.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: e,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "list" => {
                            self.expect_arity(id, args, 1)?;
                            let elems = self.open_list(args[0], cd)?;
                            tasks.push(ValTask::BuildList { count: elems.len() });
                            for &e in elems.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: e,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "set" => {
                            self.expect_arity(id, args, 1)?;
                            let elems = self.open_list(args[0], cd)?;
                            tasks.push(ValTask::BuildSet { count: elems.len() });
                            for &e in elems.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: e,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "map" => {
                            self.expect_arity(id, args, 1)?;
                            let pair_nodes = self.open_list(args[0], cd)?;
                            let mut kv_ids = Vec::with_capacity(pair_nodes.len() * 2);
                            for &pn in pair_nodes {
                                let pf = self.open_untagged(pn, 2, cd + 1)?;
                                kv_ids.push(pf[0]);
                                kv_ids.push(pf[1]);
                            }
                            tasks.push(ValTask::BuildMap {
                                pairs: pair_nodes.len(),
                            });
                            for &vid in kv_ids.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: vid,
                                    depth: cd + 2,
                                });
                            }
                        }
                        "con" => {
                            self.expect_arity(id, args, 2)?;
                            let ctor = self.pool.expect_string(args[0])?;
                            let fields = self.open_list(args[1], cd)?;
                            tasks.push(ValTask::BuildCon {
                                ctor,
                                count: fields.len(),
                            });
                            for &f in fields.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: f,
                                    depth: cd + 1,
                                });
                            }
                        }
                        "closure" => {
                            self.expect_arity(id, args, 4)?;
                            let env_nodes = self.open_list(args[0], cd)?;
                            let mut env_names = Vec::with_capacity(env_nodes.len());
                            let mut env_vals = Vec::with_capacity(env_nodes.len());
                            for &bn in env_nodes {
                                let bf = self.open_untagged(bn, 2, cd + 1)?;
                                env_names.push(self.pool.expect_string(bf[0])?);
                                env_vals.push(bf[1]);
                            }
                            let params = self.decode_params(args[1], cd)?;
                            let body = self.decode_expr(args[2], cd)?;
                            let const_nodes = self.open_list(args[3], cd)?;
                            let mut const_names = Vec::with_capacity(const_nodes.len());
                            let mut const_vals = Vec::with_capacity(const_nodes.len());
                            for &bn in const_nodes {
                                let bf = self.open_untagged(bn, 2, cd + 1)?;
                                const_names.push(self.pool.expect_string(bf[0])?);
                                const_vals.push(bf[1]);
                            }
                            tasks.push(ValTask::BuildClosure {
                                env_names,
                                params,
                                body,
                                const_names,
                            });
                            for &vid in const_vals.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: vid,
                                    depth: cd + 2,
                                });
                            }
                            for &vid in env_vals.iter().rev() {
                                tasks.push(ValTask::Enter {
                                    id: vid,
                                    depth: cd + 2,
                                });
                            }
                        }
                        "cap" => {
                            self.expect_arity(id, args, 3)?;
                            let cap = self.decode_cap(args[0], cd)?;
                            let root = self.decode_opt_string(args[1], cd)?;
                            let fake = self.decode_opt_natural(args[2], cd)?;
                            results.push(self.arena.alloc_value(Value::Cap { cap, root, fake }));
                        }
                        _ => {
                            return Err(self.pool.err_node(
                                id,
                                ErrorCode::CoreConstructor,
                                "unknown Core constructor",
                            ));
                        }
                    }
                }
                ValTask::BuildTuple { count } => {
                    let start = results.len().saturating_sub(count);
                    let elems = results.split_off(start);
                    results.push(self.arena.alloc_value(Value::Tuple(elems)));
                }
                ValTask::BuildList { count } => {
                    let start = results.len().saturating_sub(count);
                    let elems = results.split_off(start);
                    results.push(self.arena.alloc_value(Value::List(elems)));
                }
                ValTask::BuildSet { count } => {
                    let start = results.len().saturating_sub(count);
                    let elems = results.split_off(start);
                    results.push(self.arena.alloc_value(Value::Set(elems)));
                }
                ValTask::BuildMap { pairs } => {
                    let start = results.len().saturating_sub(pairs * 2);
                    let flat = results.split_off(start);
                    let mut out = Vec::with_capacity(pairs);
                    let mut iter = flat.into_iter();
                    while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
                        out.push((k, v));
                    }
                    results.push(self.arena.alloc_value(Value::Map(out)));
                }
                ValTask::BuildCon { ctor, count } => {
                    let start = results.len().saturating_sub(count);
                    let fields = results.split_off(start);
                    results.push(self.arena.alloc_value(Value::Con { ctor, fields }));
                }
                ValTask::BuildClosure {
                    env_names,
                    params,
                    body,
                    const_names,
                } => {
                    let c_start = results.len().saturating_sub(const_names.len());
                    let c_vals = results.split_off(c_start);
                    let e_start = results.len().saturating_sub(env_names.len());
                    let e_vals = results.split_off(e_start);
                    let env = env_names
                        .into_iter()
                        .zip(e_vals)
                        .map(|(name, value)| Binding { name, value })
                        .collect();
                    let consts = const_names
                        .into_iter()
                        .zip(c_vals)
                        .map(|(name, value)| Binding { name, value })
                        .collect();
                    results.push(self.arena.alloc_value(Value::Closure {
                        env,
                        params,
                        body,
                        consts,
                    }));
                }
            }
        }
        pop_item(&mut results, root_id)
    }

    fn decode_values(&mut self, id: u32, depth: usize) -> PResult<Vec<ValueId>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            out.push(self.decode_value(child, depth + 1)?);
        }
        Ok(out)
    }

    fn decode_random_state(&self, id: u32, depth: usize) -> PResult<RandomState> {
        let f = self.open_record(id, "RandomState", 4, depth)?;
        Ok(RandomState {
            s0: self.decode_bits(f[0])?,
            s1: self.decode_bits(f[1])?,
            s2: self.decode_bits(f[2])?,
            s3: self.decode_bits(f[3])?,
        })
    }

    fn decode_cap_state(&self, id: u32, depth: usize) -> PResult<CapState> {
        let f = self.open_record(id, "CapState", 9, depth)?;
        let cd = depth + 1;
        Ok(CapState {
            args: self.decode_string_list(f[0], cd)?,
            env: self.decode_string_pairs(f[1], cd)?,
            stdin: self.decode_string_list(f[2], cd)?,
            stdout: self.decode_string_list(f[3], cd)?,
            stderr: self.decode_string_list(f[4], cd)?,
            files: self.decode_string_pairs(f[5], cd)?,
            now: self.decode_integer(f[6])?,
            random: self.decode_random_state(f[7], cd)?,
            folders: self.decode_string_list(f[8], cd)?,
        })
    }

    fn decode_cap_states(&self, id: u32, depth: usize) -> PResult<Vec<CapState>> {
        let items = self.open_list(id, depth)?;
        let mut out = Vec::with_capacity(items.len());
        for &child in items {
            out.push(self.decode_cap_state(child, depth + 1)?);
        }
        Ok(out)
    }

    fn decode_world(&self, id: u32, depth: usize) -> PResult<World> {
        let f = self.open_record(id, "World", 10, depth)?;
        let cd = depth + 1;
        Ok(World {
            args: self.decode_string_list(f[0], cd)?,
            env: self.decode_string_pairs(f[1], cd)?,
            stdin: self.decode_string_list(f[2], cd)?,
            stdout: self.decode_string_list(f[3], cd)?,
            stderr: self.decode_string_list(f[4], cd)?,
            files: self.decode_string_pairs(f[5], cd)?,
            now: self.decode_integer(f[6])?,
            random: self.decode_random_state(f[7], cd)?,
            folders: self.decode_string_list(f[8], cd)?,
            fakes: self.decode_cap_states(f[9], cd)?,
        })
    }

    fn decode_bug(&self, id: u32, depth: usize) -> PResult<Bug> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "overflow" => {
                self.expect_arity(id, args, 1)?;
                Ok(Bug::Overflow(self.pool.expect_string(args[0])?))
            }
            "divByZero" => {
                self.expect_arity(id, args, 0)?;
                Ok(Bug::DivByZero)
            }
            "stop" => {
                self.expect_arity(id, args, 1)?;
                Ok(Bug::Stop(self.pool.expect_string(args[0])?))
            }
            "outside" => {
                self.expect_arity(id, args, 1)?;
                Ok(Bug::Outside(self.pool.expect_string(args[0])?))
            }
            "repeatedKey" => {
                self.expect_arity(id, args, 0)?;
                Ok(Bug::RepeatedKey)
            }
            "fileFolderConflict" => {
                self.expect_arity(id, args, 1)?;
                Ok(Bug::FileFolderConflict(self.pool.expect_string(args[0])?))
            }
            "filePathInvalid" => {
                self.expect_arity(id, args, 1)?;
                Ok(Bug::FilePathInvalid(self.pool.expect_string(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_outcome(&mut self, id: u32, depth: usize) -> PResult<Outcome> {
        let (tag, args) = self.open_tagged(id, depth)?;
        let cd = depth + 1;
        match tag {
            "ok" => {
                self.expect_arity(id, args, 2)?;
                let value = self.decode_value(args[0], cd)?;
                let world = self.decode_world(args[1], cd)?;
                Ok(Outcome::Ok { value, world })
            }
            "stopped" => {
                self.expect_arity(id, args, 2)?;
                let bug = self.decode_bug(args[0], cd)?;
                let world = self.decode_world(args[1], cd)?;
                Ok(Outcome::Stopped { bug, world })
            }
            "failed" => {
                self.expect_arity(id, args, 2)?;
                let detail = self.pool.expect_string(args[0])?;
                let world = self.decode_world(args[1], cd)?;
                Ok(Outcome::Failed { detail, world })
            }
            "jumped" => {
                self.expect_arity(id, args, 3)?;
                let name = self.pool.expect_string(args[0])?;
                let values = self.decode_values(args[1], cd)?;
                let world = self.decode_world(args[2], cd)?;
                Ok(Outcome::Jumped {
                    name,
                    values,
                    world,
                })
            }
            "wrong" => {
                self.expect_arity(id, args, 1)?;
                Ok(Outcome::Wrong(self.pool.expect_string(args[0])?))
            }
            "outOfFuel" => {
                self.expect_arity(id, args, 0)?;
                Ok(Outcome::OutOfFuel)
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_effects(&self, id: u32, depth: usize) -> PResult<Effects> {
        let f = self.open_record(id, "effects", 5, depth)?;
        let cd = depth + 1;
        Ok(Effects {
            stdout: self.decode_string_list(f[0], cd)?,
            stderr: self.decode_string_list(f[1], cd)?,
            files: self.decode_string_pairs(f[2], cd)?,
            folders: self.decode_string_list(f[3], cd)?,
            fakes: self.decode_cap_states(f[4], cd)?,
        })
    }

    fn decode_report(&self, id: u32, depth: usize) -> PResult<Report> {
        let (tag, args) = self.open_tagged(id, depth)?;
        let cd = depth + 1;
        match tag {
            "returned" => {
                self.expect_arity(id, args, 2)?;
                Ok(Report::Returned {
                    value: self.pool.expect_string(args[0])?,
                    effects: self.decode_effects(args[1], cd)?,
                })
            }
            "stopped" => {
                self.expect_arity(id, args, 2)?;
                Ok(Report::Stopped {
                    bug: self.decode_bug(args[0], cd)?,
                    effects: self.decode_effects(args[1], cd)?,
                })
            }
            "failed" => {
                self.expect_arity(id, args, 2)?;
                Ok(Report::Failed {
                    detail: self.pool.expect_string(args[0])?,
                    effects: self.decode_effects(args[1], cd)?,
                })
            }
            "outOfFuel" => {
                self.expect_arity(id, args, 0)?;
                Ok(Report::OutOfFuel)
            }
            "wrong" => {
                self.expect_arity(id, args, 1)?;
                Ok(Report::Wrong(self.pool.expect_string(args[0])?))
            }
            "parseError" => {
                self.expect_arity(id, args, 1)?;
                Ok(Report::ParseError(self.pool.expect_string(args[0])?))
            }
            "illTyped" => {
                self.expect_arity(id, args, 1)?;
                Ok(Report::IllTyped(self.pool.expect_string(args[0])?))
            }
            "invalidRun" => {
                self.expect_arity(id, args, 1)?;
                Ok(Report::InvalidRun(self.pool.expect_string(args[0])?))
            }
            "ioError" => {
                self.expect_arity(id, args, 1)?;
                Ok(Report::IoError(self.pool.expect_string(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_selection(&mut self, id: u32, depth: usize) -> PResult<Selection> {
        let (tag, args) = self.open_tagged(id, depth)?;
        match tag {
            "entry" => {
                self.expect_arity(id, args, 1)?;
                Ok(Selection::Entry(self.decode_values(args[0], depth + 1)?))
            }
            "test" => {
                self.expect_arity(id, args, 1)?;
                Ok(Selection::Test(self.pool.expect_string(args[0])?))
            }
            _ => {
                Err(self
                    .pool
                    .err_node(id, ErrorCode::CoreConstructor, "unknown Core constructor"))
            }
        }
    }

    fn decode_run(&mut self, id: u32, depth: usize) -> PResult<Run> {
        let f = self.open_record(id, "Run", 4, depth)?;
        let cd = depth + 1;
        let program = self.decode_program(f[0], cd)?;
        let world = self.decode_world(f[1], cd)?;
        let selection = self.decode_selection(f[2], cd)?;
        let fuel = self.decode_natural(f[3])?;
        Ok(Run {
            program,
            world,
            selection,
            fuel,
        })
    }

    fn decode_document(&mut self, kind: CoreTextKind, id: u32) -> PResult<CoreDocument> {
        let depth = 2;
        match kind {
            CoreTextKind::Type => Ok(CoreDocument::Type(self.decode_ty(id, depth)?)),
            CoreTextKind::Cap => Ok(CoreDocument::Cap(self.decode_cap(id, depth)?)),
            CoreTextKind::Literal => Ok(CoreDocument::Literal(self.decode_lit(id, depth)?)),
            CoreTextKind::Primitive => Ok(CoreDocument::Primitive(self.decode_prim(id, depth)?)),
            CoreTextKind::Expr => Ok(CoreDocument::Expr(self.decode_expr(id, depth)?)),
            CoreTextKind::Program => Ok(CoreDocument::Program(self.decode_program(id, depth)?)),
            CoreTextKind::Value => Ok(CoreDocument::Value(self.decode_value(id, depth)?)),
            CoreTextKind::World => Ok(CoreDocument::World(self.decode_world(id, depth)?)),
            CoreTextKind::Bug => Ok(CoreDocument::Bug(self.decode_bug(id, depth)?)),
            CoreTextKind::Outcome => Ok(CoreDocument::Outcome(self.decode_outcome(id, depth)?)),
            CoreTextKind::Effects => Ok(CoreDocument::Effects(self.decode_effects(id, depth)?)),
            CoreTextKind::Report => Ok(CoreDocument::Report(self.decode_report(id, depth)?)),
            CoreTextKind::Selection => {
                Ok(CoreDocument::Selection(self.decode_selection(id, depth)?))
            }
            CoreTextKind::Run => Ok(CoreDocument::Run(self.decode_run(id, depth)?)),
            CoreTextKind::CapState => Ok(CoreDocument::CapState(self.decode_cap_state(id, depth)?)),
            CoreTextKind::RandomState => Ok(CoreDocument::RandomState(
                self.decode_random_state(id, depth)?,
            )),
        }
    }
}

fn pop_item<T>(vec: &mut Vec<T>, err_node: u32) -> PResult<T> {
    vec.pop().ok_or(ParseErr {
        code: ErrorCode::CoreField,
        start: err_node,
        end: err_node,
        message: "internal decoder stack underflow",
    })
}

fn record_error(diags: &mut DiagBag, err: ParseErr) {
    let diag = Diagnostic::new(err.code, Span::new(0, err.start, err.end), err.message);
    let _ = diags.push(diag);
}

pub fn parse_document(
    kind: CoreTextKind,
    bytes: &[u8],
    diags: &mut DiagBag,
) -> Option<ParsedCore<CoreDocument>> {
    parse_document_with_scratch_limit(kind, bytes, MO_LIMIT_CORE_SCRATCH_SIZE, diags)
}

pub fn parse_document_with_scratch_limit(
    kind: CoreTextKind,
    bytes: &[u8],
    scratch_limit: u64,
    diags: &mut DiagBag,
) -> Option<ParsedCore<CoreDocument>> {
    if (bytes.len() as u64) > MO_LIMIT_CORE_TEXT_SIZE {
        record_error(
            diags,
            err_at(
                ErrorCode::CoreTextLimit,
                0,
                0,
                "Core text file is too large",
            ),
        );
        return None;
    }
    let input = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => {
            let start = e.valid_up_to();
            record_error(
                diags,
                err_at(
                    ErrorCode::CoreUtf8,
                    start,
                    start + 1,
                    "input is not valid UTF-8",
                ),
            );
            return None;
        }
    };

    let (pool, root_id) = match lex(input) {
        Ok(v) => v,
        Err(err) => {
            record_error(diags, err);
            return None;
        }
    };

    let lex_scratch = (pool.nodes.len() as u64)
        .saturating_mul(std::mem::size_of::<Sexp>() as u64)
        .saturating_add(input.len() as u64);
    if lex_scratch > scratch_limit {
        record_error(
            diags,
            err_at(
                ErrorCode::CoreNoMemory,
                0,
                0,
                "Core parser exceeded its scratch memory limit",
            ),
        );
        return None;
    }

    let root_children = match &pool.get(root_id).kind {
        SexpKind::Node(cs) if cs.len() == 3 && pool.atom_is(cs[0], "core") => cs,
        _ => {
            record_error(
                diags,
                pool.err_node(
                    root_id,
                    ErrorCode::CoreSyntax,
                    "expected (core version payload)",
                ),
            );
            return None;
        }
    };

    if !pool.atom_is(root_children[1], MO_CORE_TEXT_VERSION) {
        record_error(
            diags,
            pool.err_node(
                root_children[1],
                ErrorCode::CoreVersion,
                "unsupported Core text version",
            ),
        );
        return None;
    }

    let payload_id = root_children[2];
    let mut decoder = Decoder::new(&pool);
    let doc = match decoder.decode_document(kind, payload_id) {
        Ok(d) => d,
        Err(err) => {
            record_error(diags, err);
            return None;
        }
    };

    let arena_scratch = (decoder.arena.expr_count() as u64)
        .saturating_mul(std::mem::size_of::<Expr>() as u64)
        .saturating_add(
            (decoder.arena.ty_count() as u64).saturating_mul(std::mem::size_of::<Ty>() as u64),
        );
    if lex_scratch.saturating_add(arena_scratch) > scratch_limit {
        record_error(
            diags,
            err_at(
                ErrorCode::CoreNoMemory,
                0,
                0,
                "Core parser exceeded its scratch memory limit",
            ),
        );
        return None;
    }

    let meta_ok = match &doc {
        CoreDocument::Program(p) => metadata_valid(&decoder.arena, p),
        CoreDocument::Run(r) => metadata_valid(&decoder.arena, &r.program),
        _ => true,
    };
    if !meta_ok {
        record_error(
            diags,
            pool.err_node(
                payload_id,
                ErrorCode::CoreField,
                "invalid compiler metadata shape",
            ),
        );
        return None;
    }

    if print_document(&decoder.arena, &doc).is_err() {
        record_error(
            diags,
            pool.err_node(
                payload_id,
                ErrorCode::CoreTextLimit,
                "canonical Core text exceeds a limit",
            ),
        );
        return None;
    }

    Some(ParsedCore {
        arena: decoder.arena,
        value: doc,
    })
}

pub fn parse_program(bytes: &[u8], diags: &mut DiagBag) -> Option<ParsedCore<Program>> {
    let parsed = parse_document(CoreTextKind::Program, bytes, diags)?;
    match parsed.value {
        CoreDocument::Program(program) => Some(ParsedCore {
            arena: parsed.arena,
            value: program,
        }),
        _ => None,
    }
}

pub fn parse_run(bytes: &[u8], diags: &mut DiagBag) -> Option<ParsedCore<Run>> {
    let parsed = parse_document(CoreTextKind::Run, bytes, diags)?;
    match parsed.value {
        CoreDocument::Run(run) => Some(ParsedCore {
            arena: parsed.arena,
            value: run,
        }),
        _ => None,
    }
}

#[must_use]
pub fn detect_kind(bytes: &[u8]) -> Option<CoreTextKind> {
    if (bytes.len() as u64) > MO_LIMIT_CORE_TEXT_SIZE {
        return None;
    }
    let input = std::str::from_utf8(bytes).ok()?;
    let (pool, root_id) = lex(input).ok()?;
    let SexpKind::Node(root_cs) = &pool.get(root_id).kind else {
        return None;
    };
    if root_cs.len() != 3 || !pool.atom_is(root_cs[0], "core") {
        return None;
    }
    let payload_id = root_cs[2];
    let SexpKind::Node(payload_cs) = &pool.get(payload_id).kind else {
        return None;
    };
    let head = pool.atom_str(*payload_cs.first()?)?;
    let arity = payload_cs.len() - 1;
    match head {
        "Run" => Some(CoreTextKind::Run),
        "Program" => Some(CoreTextKind::Program),
        "World" => Some(CoreTextKind::World),
        "CapState" => Some(CoreTextKind::CapState),
        "RandomState" => Some(CoreTextKind::RandomState),
        "effects" => Some(CoreTextKind::Effects),
        "returned" | "parseError" | "illTyped" | "invalidRun" | "ioError" => {
            Some(CoreTextKind::Report)
        }
        "ok" | "jumped" => Some(CoreTextKind::Outcome),
        "stopped" | "failed" => {
            let second = payload_cs.get(2)?;
            if let SexpKind::Node(sc) = &pool.get(*second).kind
                && let Some(&sh) = sc.first()
                && pool.atom_is(sh, "effects")
            {
                Some(CoreTextKind::Report)
            } else {
                Some(CoreTextKind::Outcome)
            }
        }
        "overflow" | "divByZero" | "outside" | "repeatedKey" | "fileFolderConflict"
        | "filePathInvalid" => Some(CoreTextKind::Bug),
        "entry" | "test" => Some(CoreTextKind::Selection),
        "io" | "unicode16" | "regex" | "compress" | "tz" | "crypto" | "sim" | "big" | "dec"
        | "not" | "cmp" | "eq" | "structural" => Some(CoreTextKind::Primitive),
        "lit" | "var" | "global" | "let_" | "lam" | "app" | "call" | "proj" | "case_" | "if_"
        | "prim" | "stopExpr" | "fail" | "join" | "jump" => Some(CoreTextKind::Expr),
        "console" | "files" | "readFiles" | "clock" | "random" | "args" | "env" | "network"
        | "connection" | "sqlite" | "database" | "command" | "secureRandom" | "file"
        | "process" => Some(CoreTextKind::Cap),
        "closure" => Some(CoreTextKind::Value),
        "ordering" | "fileError" | "entryKind" | "simulation" | "simulationError"
        | "networkError" | "sqliteValue" | "sqliteRows" | "sqliteError" | "data" | "option"
        | "result" | "fn" => Some(CoreTextKind::Type),
        other if mo_def::stdlib_types::StdlibTypeId::by_wire_name(other).is_some() => {
            Some(CoreTextKind::Type)
        }
        "list" | "map" | "set" => {
            if (head == "list" && arity == 2)
                || (head == "set" && arity == 2)
                || (head == "map" && arity == 3)
            {
                Some(CoreTextKind::Primitive)
            } else if head == "map" && arity == 2 {
                Some(CoreTextKind::Type)
            } else {
                let first = payload_cs.get(1)?;
                if let SexpKind::Node(fc) = &pool.get(*first).kind
                    && let Some(&fh) = fc.first()
                    && pool.atom_str(fh).is_some()
                {
                    Some(CoreTextKind::Type)
                } else {
                    Some(CoreTextKind::Value)
                }
            }
        }
        "tuple" => {
            let mut d = DiagBag::new();
            if parse_document(CoreTextKind::Type, bytes, &mut d).is_some() {
                Some(CoreTextKind::Type)
            } else {
                let mut d2 = DiagBag::new();
                if parse_document(CoreTextKind::Value, bytes, &mut d2).is_some() {
                    Some(CoreTextKind::Value)
                } else {
                    Some(CoreTextKind::Expr)
                }
            }
        }
        "int" | "bigInt" | "byte" | "decimal" | "float" | "bool" | "char" | "text" | "bytes"
        | "unit" | "time" | "duration" | "range" => {
            if arity == 0 {
                if head == "unit" {
                    Some(CoreTextKind::Literal)
                } else {
                    Some(CoreTextKind::Type)
                }
            } else if head == "range" && arity == 2 {
                Some(CoreTextKind::Value)
            } else if arity == 1 {
                let arg = payload_cs[1];
                if matches!(pool.get(arg).kind, SexpKind::Node(_)) && head != "bytes" {
                    Some(CoreTextKind::Primitive)
                } else {
                    Some(CoreTextKind::Literal)
                }
            } else {
                None
            }
        }
        "con" => {
            if arity == 3 {
                Some(CoreTextKind::Expr)
            } else {
                Some(CoreTextKind::Value)
            }
        }
        "cap" => {
            if arity == 1 {
                Some(CoreTextKind::Type)
            } else {
                Some(CoreTextKind::Value)
            }
        }
        "stop" => Some(CoreTextKind::Expr),
        "outOfFuel" | "wrong" => Some(CoreTextKind::Outcome),
        _ => None,
    }
}
