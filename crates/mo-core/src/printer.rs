use mo_base::Span;
use mo_def::MO_CORE_TEXT_VERSION;
use mo_def::limits::{MO_LIMIT_CORE_DEPTH, MO_LIMIT_CORE_NODES, MO_LIMIT_CORE_TEXT_SIZE};
use thiserror::Error;

use crate::ir::{
    Arm, BodyMeta, Bug, Cap, CapState, CoreArena, CoreDocument, CoreInteger, CoreNatural, Effects,
    Expr, ExprId, IoOp, ListOp, Lit, MapOp, Metadata, Outcome, Param, Prim, Program, RandomState,
    Report, Run, Selection, SimOp, Ty, TyId, Value, ValueId, World,
};
use crate::metadata::metadata_valid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CorePrintError {
    #[error("canonical Core text exceeds node, nesting, or byte limit")]
    LimitExceeded,
    #[error("invalid compiler metadata shape")]
    InvalidMetadata,
    #[error("invalid Core integer or natural digits")]
    InvalidInteger,
    #[error("invalid Core arena reference")]
    InvalidArenaRef,
}

struct Printer<'a> {
    arena: &'a CoreArena,
    out: Vec<u8>,
    nodes: usize,
    limit_bytes: usize,
}

type PrintRes = Result<(), CorePrintError>;

impl<'a> Printer<'a> {
    fn new(arena: &'a CoreArena) -> Self {
        Self {
            arena,
            out: Vec::new(),
            nodes: 3,
            limit_bytes: MO_LIMIT_CORE_TEXT_SIZE as usize,
        }
    }

    fn push_byte(&mut self, b: u8) -> PrintRes {
        if self.out.len() >= self.limit_bytes {
            return Err(CorePrintError::LimitExceeded);
        }
        self.out.push(b);
        Ok(())
    }

    fn push_bytes(&mut self, data: &[u8]) -> PrintRes {
        if data.len() > self.limit_bytes.saturating_sub(self.out.len()) {
            return Err(CorePrintError::LimitExceeded);
        }
        self.out.extend_from_slice(data);
        Ok(())
    }

    fn push_str(&mut self, s: &str) -> PrintRes {
        self.push_bytes(s.as_bytes())
    }

    fn bump_node(&mut self) -> PrintRes {
        self.nodes += 1;
        if self.nodes > MO_LIMIT_CORE_NODES as usize {
            return Err(CorePrintError::LimitExceeded);
        }
        Ok(())
    }

    fn check_container(&mut self, depth: usize) -> PrintRes {
        self.bump_node()?;
        if depth > MO_LIMIT_CORE_DEPTH as usize {
            return Err(CorePrintError::LimitExceeded);
        }
        Ok(())
    }

    fn begin_tagged(&mut self, wire: &str, depth: usize) -> PrintRes {
        self.check_container(depth)?;
        self.bump_node()?;
        self.push_byte(b'(')?;
        self.push_str(wire)
    }

    fn begin_untagged(&mut self, depth: usize) -> PrintRes {
        self.check_container(depth)?;
        self.push_byte(b'(')
    }

    fn begin_list(&mut self, len: usize, depth: usize) -> PrintRes {
        self.check_container(depth)?;
        if len > MO_LIMIT_CORE_NODES as usize {
            return Err(CorePrintError::LimitExceeded);
        }
        self.push_byte(b'(')
    }

    fn write_string(&mut self, s: &str) -> PrintRes {
        self.bump_node()?;
        self.write_quoted(s)
    }

    fn write_quoted(&mut self, s: &str) -> PrintRes {
        if s.len() > self.limit_bytes {
            return Err(CorePrintError::LimitExceeded);
        }
        self.push_byte(b'"')?;
        for ch in s.chars() {
            match ch {
                '"' => self.push_str("\\\"")?,
                '\\' => self.push_str("\\\\")?,
                '\n' => self.push_str("\\n")?,
                '\r' => self.push_str("\\r")?,
                '\t' => self.push_str("\\t")?,
                c if (c as u32) < 32 || (c as u32) == 127 => {
                    self.push_str("\\u{")?;
                    self.write_hex_minimal(c as u32)?;
                    self.push_byte(b'}')?;
                }
                c => {
                    let mut buf = [0u8; 4];
                    self.push_str(c.encode_utf8(&mut buf))?;
                }
            }
        }
        self.push_byte(b'"')
    }

    fn write_hex_minimal(&mut self, mut n: u32) -> PrintRes {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut buf = [b'0'; 8];
        let mut i = 8;
        loop {
            i -= 1;
            buf[i] = HEX[(n & 0xF) as usize];
            n >>= 4;
            if n == 0 {
                break;
            }
        }
        self.push_bytes(&buf[i..])
    }

    fn write_hex_u64(&mut self, mut n: u64) -> PrintRes {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut buf = [b'0'; 16];
        for idx in (0..16).rev() {
            buf[idx] = HEX[(n & 0xF) as usize];
            n >>= 4;
        }
        self.push_str("0x")?;
        self.push_bytes(&buf)
    }

    fn write_bits(&mut self, bits: u64) -> PrintRes {
        self.bump_node()?;
        self.write_hex_u64(bits)
    }

    fn write_integer(&mut self, n: &CoreInteger) -> PrintRes {
        self.bump_node()?;
        let Some((neg, digits)) = n.canonical_parts() else {
            return Err(CorePrintError::InvalidInteger);
        };
        if neg {
            self.push_byte(b'-')?;
        }
        self.push_str(digits)
    }

    fn write_natural(&mut self, n: &CoreNatural) -> PrintRes {
        self.bump_node()?;
        let Some(digits) = n.canonical_digits() else {
            return Err(CorePrintError::InvalidInteger);
        };
        self.push_str(digits)
    }

    fn write_u32(&mut self, n: u32) -> PrintRes {
        self.bump_node()?;
        let mut buf = [0u8; 10];
        let mut i = 10;
        let mut v = n;
        loop {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.push_bytes(&buf[i..])
    }

    fn write_bool(&mut self, b: bool) -> PrintRes {
        self.bump_node()?;
        self.push_str(if b { "true" } else { "false" })
    }

    fn write_char(&mut self, ch: char) -> PrintRes {
        self.bump_node()?;
        let mut buf = [0u8; 4];
        self.write_quoted(ch.encode_utf8(&mut buf))
    }

    fn write_string_list(&mut self, list: &[String], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, s) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_string(s)?;
        }
        self.push_byte(b')')
    }

    fn write_u32_list(&mut self, list: &[u32], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, &n) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_u32(n)?;
        }
        self.push_byte(b')')
    }

    fn write_integer_list(&mut self, list: &[CoreInteger], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, n) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_integer(n)?;
        }
        self.push_byte(b')')
    }

    fn write_string_pairs(&mut self, list: &[(String, String)], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, (k, v)) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_untagged(depth + 1)?;
            self.write_string(k)?;
            self.push_byte(b' ')?;
            self.write_string(v)?;
            self.push_byte(b')')?;
        }
        self.push_byte(b')')
    }

    fn write_cap(&mut self, cap: Cap, depth: usize) -> PrintRes {
        self.begin_tagged(cap.wire_name(), depth)?;
        self.push_byte(b')')
    }

    fn write_ty(&mut self, root: TyId, root_depth: usize) -> PrintRes {
        enum Task {
            Ty(TyId, usize),
            Space,
            Close,
        }
        let mut stack = vec![Task::Ty(root, root_depth)];
        while let Some(task) = stack.pop() {
            match task {
                Task::Space => self.push_byte(b' ')?,
                Task::Close => self.push_byte(b')')?,
                Task::Ty(id, depth) => {
                    let ty = self
                        .arena
                        .ty_opt(id)
                        .ok_or(CorePrintError::InvalidArenaRef)?;
                    let cd = depth + 1;
                    match ty {
                        Ty::Int => {
                            self.begin_tagged("int", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::BigInt => {
                            self.begin_tagged("bigInt", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Byte => {
                            self.begin_tagged("byte", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Decimal => {
                            self.begin_tagged("decimal", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Float => {
                            self.begin_tagged("float", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Bool => {
                            self.begin_tagged("bool", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Char => {
                            self.begin_tagged("char", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Text => {
                            self.begin_tagged("text", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Bytes => {
                            self.begin_tagged("bytes", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Unit => {
                            self.begin_tagged("unit", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Range => {
                            self.begin_tagged("range", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Time => {
                            self.begin_tagged("time", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Duration => {
                            self.begin_tagged("duration", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Ordering => {
                            self.begin_tagged("ordering", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::FileError => {
                            self.begin_tagged("fileError", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Entry => {
                            self.begin_tagged("entry", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::EntryKind => {
                            self.begin_tagged("entryKind", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Simulation => {
                            self.begin_tagged("simulation", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::SimulationError => {
                            self.begin_tagged("simulationError", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::NetworkError => {
                            self.begin_tagged("networkError", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::SqliteValue => {
                            self.begin_tagged("sqliteValue", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::SqliteRows => {
                            self.begin_tagged("sqliteRows", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::SqliteError => {
                            self.begin_tagged("sqliteError", depth)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Data(name) => {
                            self.begin_tagged("data", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b')')?;
                        }
                        Ty::Cap(cap) => {
                            self.begin_tagged("cap", depth)?;
                            self.push_byte(b' ')?;
                            self.write_cap(*cap, cd)?;
                            self.push_byte(b')')?;
                        }
                        Ty::SendError => self.write_nullary("sendError", depth)?,
                        Ty::ReceiveError => self.write_nullary("receiveError", depth)?,
                        Ty::SpawnError => self.write_nullary("spawnError", depth)?,
                        Ty::ProcessError => self.write_nullary("processError", depth)?,
                        Ty::SwapError => self.write_nullary("swapError", depth)?,
                        Ty::ExitReason => self.write_nullary("exitReason", depth)?,
                        Ty::SpawnOptions => self.write_nullary("spawnOptions", depth)?,
                        Ty::HttpServerError => self.write_nullary("httpServerError", depth)?,
                        Ty::HttpWsMessage => self.write_nullary("httpWsMessage", depth)?,
                        Ty::Stdlib(id) => self.write_nullary(id.spec().wire_name, depth)?,
                        Ty::Pid(elem) => {
                            self.begin_tagged("pid", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*elem, cd));
                        }
                        Ty::Mailbox(elem) => {
                            self.begin_tagged("mailbox", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*elem, cd));
                        }
                        Ty::InboxItem(elem) => {
                            self.begin_tagged("inboxItem", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*elem, cd));
                        }
                        Ty::List(elem) => {
                            self.begin_tagged("list", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*elem, cd));
                        }
                        Ty::Set(elem) => {
                            self.begin_tagged("set", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*elem, cd));
                        }
                        Ty::Option(elem) => {
                            self.begin_tagged("option", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*elem, cd));
                        }
                        Ty::Map { key, value } => {
                            self.begin_tagged("map", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*value, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Ty(*key, cd));
                        }
                        Ty::Result { ok, err } => {
                            self.begin_tagged("result", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*err, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Ty(*ok, cd));
                        }
                        Ty::Tuple(elems) => {
                            self.begin_tagged("tuple", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(elems.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &e) in elems.iter().enumerate().rev() {
                                stack.push(Task::Ty(e, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Ty::Fn { params, ret } => {
                            self.begin_tagged("fn", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(params.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Ty(*ret, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Close);
                            for (i, &p) in params.iter().enumerate().rev() {
                                stack.push(Task::Ty(p, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn write_ty_list(&mut self, list: &[TyId], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, &ty) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_ty(ty, depth + 1)?;
        }
        self.push_byte(b')')
    }

    fn write_params(&mut self, params: &[Param], depth: usize) -> PrintRes {
        self.begin_list(params.len(), depth)?;
        for (i, p) in params.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_untagged(depth + 1)?;
            self.write_string(&p.name)?;
            self.push_byte(b' ')?;
            self.write_ty(p.ty, depth + 2)?;
            self.push_byte(b')')?;
        }
        self.push_byte(b')')
    }

    fn write_lit(&mut self, lit: &Lit, depth: usize) -> PrintRes {
        let cd = depth + 1;
        match lit {
            Lit::Int(n) => {
                self.begin_tagged("int", depth)?;
                self.push_byte(b' ')?;
                self.write_integer(n)?;
            }
            Lit::BigInt(n) => {
                self.begin_tagged("bigInt", depth)?;
                self.push_byte(b' ')?;
                self.write_integer(n)?;
            }
            Lit::Byte(n) => {
                self.begin_tagged("byte", depth)?;
                self.push_byte(b' ')?;
                self.write_integer(n)?;
            }
            Lit::Decimal(n) => {
                self.begin_tagged("decimal", depth)?;
                self.push_byte(b' ')?;
                self.write_integer(n)?;
            }
            Lit::Float(bits) => {
                self.begin_tagged("float", depth)?;
                self.push_byte(b' ')?;
                self.write_bits(*bits)?;
            }
            Lit::Bool(b) => {
                self.begin_tagged("bool", depth)?;
                self.push_byte(b' ')?;
                self.write_bool(*b)?;
            }
            Lit::Char(ch) => {
                self.begin_tagged("char", depth)?;
                self.push_byte(b' ')?;
                self.write_char(*ch)?;
            }
            Lit::Text(s) => {
                self.begin_tagged("text", depth)?;
                self.push_byte(b' ')?;
                self.write_string(s)?;
            }
            Lit::Bytes(bs) => {
                self.begin_tagged("bytes", depth)?;
                self.push_byte(b' ')?;
                self.write_integer_list(bs, cd)?;
            }
            Lit::Unit => {
                self.begin_tagged("unit", depth)?;
            }
            Lit::Time(n) => {
                self.begin_tagged("time", depth)?;
                self.push_byte(b' ')?;
                self.write_integer(n)?;
            }
            Lit::Duration(n) => {
                self.begin_tagged("duration", depth)?;
                self.push_byte(b' ')?;
                self.write_integer(n)?;
            }
        }
        self.push_byte(b')')
    }

    fn write_nullary(&mut self, wire: &str, depth: usize) -> PrintRes {
        self.begin_tagged(wire, depth)?;
        self.push_byte(b')')
    }

    fn write_prim(&mut self, prim: &Prim, depth: usize) -> PrintRes {
        let cd = depth + 1;
        match prim {
            Prim::Int(op) => {
                self.begin_tagged("int", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Big(op) => {
                self.begin_tagged("big", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Byte(op) => {
                self.begin_tagged("byte", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Dec(op) => {
                self.begin_tagged("dec", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Float(op) => {
                self.begin_tagged("float", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Not => {
                self.begin_tagged("not", depth)?;
            }
            Prim::Cmp { base, op } => {
                self.begin_tagged("cmp", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(base.wire_name(), cd)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Char(op) => {
                self.begin_tagged("char", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Text(op) => {
                self.begin_tagged("text", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Bytes(op) => {
                self.begin_tagged("bytes", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Range(op) => {
                self.begin_tagged("range", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Unicode16(op) => {
                self.begin_tagged("unicode16", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Crypto(op) => {
                self.begin_tagged("crypto", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Regex(op) => {
                self.begin_tagged("regex", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Compress(op) => {
                self.begin_tagged("compress", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Tz(op) => {
                self.begin_tagged("tz", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Json(op) => {
                self.begin_tagged("json", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Sim(op) => {
                self.begin_tagged("sim", depth)?;
                self.push_byte(b' ')?;
                match op {
                    SimOp::Start { descriptor } => {
                        self.begin_tagged("start", cd)?;
                        self.push_byte(b' ')?;
                        self.write_natural(descriptor)?;
                        self.push_byte(b')')?;
                    }
                    SimOp::Send {
                        descriptor,
                        tool,
                        arguments,
                        result,
                    } => {
                        self.begin_tagged("send", cd)?;
                        self.push_byte(b' ')?;
                        self.write_natural(descriptor)?;
                        self.push_byte(b' ')?;
                        self.write_natural(tool)?;
                        self.push_byte(b' ')?;
                        self.write_ty_list(arguments, cd + 1)?;
                        self.push_byte(b' ')?;
                        self.write_ty(*result, cd + 1)?;
                        self.push_byte(b')')?;
                    }
                    SimOp::Advance => self.write_nullary("advance", cd)?,
                    SimOp::Crash => self.write_nullary("crash", cd)?,
                    SimOp::Restart => self.write_nullary("restart", cd)?,
                }
            }
            Prim::Time(op) => {
                self.begin_tagged("time", depth)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::List { ty, op } => {
                self.begin_tagged("list", depth)?;
                self.push_byte(b' ')?;
                self.write_ty(*ty, cd)?;
                self.push_byte(b' ')?;
                match op {
                    ListOp::Lit(n) => {
                        self.begin_tagged("lit", cd)?;
                        self.push_byte(b' ')?;
                        self.write_natural(n)?;
                        self.push_byte(b')')?;
                    }
                    ListOp::Nullary(n) => self.write_nullary(n.wire_name(), cd)?,
                    ListOp::Zip(other) => {
                        self.begin_tagged("zip", cd)?;
                        self.push_byte(b' ')?;
                        self.write_ty(*other, cd + 1)?;
                        self.push_byte(b')')?;
                    }
                }
            }
            Prim::Map { key, value, op } => {
                self.begin_tagged("map", depth)?;
                self.push_byte(b' ')?;
                self.write_ty(*key, cd)?;
                self.push_byte(b' ')?;
                self.write_ty(*value, cd)?;
                self.push_byte(b' ')?;
                match op {
                    MapOp::Nullary(n) => self.write_nullary(n.wire_name(), cd)?,
                    MapOp::Lit(n) => {
                        self.begin_tagged("lit", cd)?;
                        self.push_byte(b' ')?;
                        self.write_natural(n)?;
                        self.push_byte(b')')?;
                    }
                }
            }
            Prim::Set { ty, op } => {
                self.begin_tagged("set", depth)?;
                self.push_byte(b' ')?;
                self.write_ty(*ty, cd)?;
                self.push_byte(b' ')?;
                self.write_nullary(op.wire_name(), cd)?;
            }
            Prim::Eq(ty) => {
                self.begin_tagged("eq", depth)?;
                self.push_byte(b' ')?;
                self.write_ty(*ty, cd)?;
            }
            Prim::Structural(ty) => {
                self.begin_tagged("structural", depth)?;
                self.push_byte(b' ')?;
                self.write_ty(*ty, cd)?;
            }
            Prim::Io(op) => {
                self.begin_tagged("io", depth)?;
                self.push_byte(b' ')?;
                match op {
                    IoOp::Process(op, ty) => {
                        self.begin_tagged(op.wire_name(), cd)?;
                        self.push_byte(b' ')?;
                        self.write_ty(*ty, cd + 1)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::ProcessSwap(msg_ty, state_ty) => {
                        self.begin_tagged("mailboxSwap", cd)?;
                        self.push_byte(b' ')?;
                        self.write_ty(*msg_ty, cd + 1)?;
                        self.push_byte(b' ')?;
                        self.write_ty(*state_ty, cd + 1)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::Nullary(n) => self.write_nullary(n.wire_name(), cd)?,
                    IoOp::ReadText { ro } => {
                        self.begin_tagged("readText", cd)?;
                        self.push_byte(b' ')?;
                        self.write_bool(*ro)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::ReadBytes { ro } => {
                        self.begin_tagged("readBytes", cd)?;
                        self.push_byte(b' ')?;
                        self.write_bool(*ro)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::List { ro } => {
                        self.begin_tagged("list", cd)?;
                        self.push_byte(b' ')?;
                        self.write_bool(*ro)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::Entries { ro } => {
                        self.begin_tagged("entries", cd)?;
                        self.push_byte(b' ')?;
                        self.write_bool(*ro)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::Exists { ro } => {
                        self.begin_tagged("exists", cd)?;
                        self.push_byte(b' ')?;
                        self.write_bool(*ro)?;
                        self.push_byte(b')')?;
                    }
                    IoOp::Within { ro } => {
                        self.begin_tagged("within", cd)?;
                        self.push_byte(b' ')?;
                        self.write_bool(*ro)?;
                        self.push_byte(b')')?;
                    }
                }
            }
        }
        self.push_byte(b')')
    }

    fn write_expr(&mut self, root: ExprId, root_depth: usize) -> PrintRes {
        enum Task<'a> {
            Expr(ExprId, usize),
            OpenList(usize, usize),
            ArmHeader(&'a Arm, usize),
            Natural(&'a CoreNatural),
            Space,
            Close,
        }

        let mut stack = vec![Task::Expr(root, root_depth)];
        while let Some(task) = stack.pop() {
            match task {
                Task::Space => self.push_byte(b' ')?,
                Task::Close => self.push_byte(b')')?,
                Task::OpenList(len, depth) => self.begin_list(len, depth)?,
                Task::Natural(n) => self.write_natural(n)?,
                Task::ArmHeader(arm, depth) => {
                    self.begin_untagged(depth)?;
                    self.write_string(&arm.ctor)?;
                    self.push_byte(b' ')?;
                    self.write_string_list(&arm.names, depth + 1)?;
                    self.push_byte(b' ')?;
                }
                Task::Expr(id, depth) => {
                    let expr = self
                        .arena
                        .expr_opt(id)
                        .ok_or(CorePrintError::InvalidArenaRef)?;
                    let cd = depth + 1;
                    match expr {
                        Expr::Lit(lit) => {
                            self.begin_tagged("lit", depth)?;
                            self.push_byte(b' ')?;
                            self.write_lit(lit, cd)?;
                            self.push_byte(b')')?;
                        }
                        Expr::Var(name) => {
                            self.begin_tagged("var", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b')')?;
                        }
                        Expr::Global(name) => {
                            self.begin_tagged("global", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b')')?;
                        }
                        Expr::Stop(msg) => {
                            self.begin_tagged("stop", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(msg)?;
                            self.push_byte(b')')?;
                        }
                        Expr::StopExpr(inner) => {
                            self.begin_tagged("stopExpr", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Expr(*inner, cd));
                        }
                        Expr::Let { name, bound, body } => {
                            self.begin_tagged("let_", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Expr(*body, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*bound, cd));
                        }
                        Expr::Lam { params, body } => {
                            self.begin_tagged("lam", depth)?;
                            self.push_byte(b' ')?;
                            self.write_params(params, cd)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Expr(*body, cd));
                        }
                        Expr::App { func, args } => {
                            self.begin_tagged("app", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &a) in args.iter().enumerate().rev() {
                                stack.push(Task::Expr(a, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                            stack.push(Task::OpenList(args.len(), cd));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*func, cd));
                        }
                        Expr::Call { name, args } => {
                            self.begin_tagged("call", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b' ')?;
                            self.begin_list(args.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &a) in args.iter().enumerate().rev() {
                                stack.push(Task::Expr(a, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Expr::Tuple(elems) => {
                            self.begin_tagged("tuple", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(elems.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &e) in elems.iter().enumerate().rev() {
                                stack.push(Task::Expr(e, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Expr::Proj { expr: inner, index } => {
                            self.begin_tagged("proj", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Natural(index));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*inner, cd));
                        }
                        Expr::Con { ty, ctor, args } => {
                            self.begin_tagged("con", depth)?;
                            self.push_byte(b' ')?;
                            self.write_ty(*ty, cd)?;
                            self.push_byte(b' ')?;
                            self.write_string(ctor)?;
                            self.push_byte(b' ')?;
                            self.begin_list(args.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &a) in args.iter().enumerate().rev() {
                                stack.push(Task::Expr(a, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Expr::Case { expr: scrut, arms } => {
                            self.begin_tagged("case_", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, arm) in arms.iter().enumerate().rev() {
                                stack.push(Task::Close);
                                stack.push(Task::Expr(arm.body, cd + 2));
                                stack.push(Task::ArmHeader(arm, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                            stack.push(Task::OpenList(arms.len(), cd));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*scrut, cd));
                        }
                        Expr::If { cond, then_, else_ } => {
                            self.begin_tagged("if_", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Expr(*else_, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*then_, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*cond, cd));
                        }
                        Expr::Prim { prim, args } => {
                            self.begin_tagged("prim", depth)?;
                            self.push_byte(b' ')?;
                            self.write_prim(prim, cd)?;
                            self.push_byte(b' ')?;
                            self.begin_list(args.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &a) in args.iter().enumerate().rev() {
                                stack.push(Task::Expr(a, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Expr::Fail(inner) => {
                            self.begin_tagged("fail", depth)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Expr(*inner, cd));
                        }
                        Expr::Join {
                            name,
                            params,
                            body,
                            rest,
                        } => {
                            self.begin_tagged("join", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b' ')?;
                            self.write_params(params, cd)?;
                            self.push_byte(b' ')?;
                            stack.push(Task::Close);
                            stack.push(Task::Expr(*rest, cd));
                            stack.push(Task::Space);
                            stack.push(Task::Expr(*body, cd));
                        }
                        Expr::Jump { name, args } => {
                            self.begin_tagged("jump", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(name)?;
                            self.push_byte(b' ')?;
                            self.begin_list(args.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &a) in args.iter().enumerate().rev() {
                                stack.push(Task::Expr(a, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn write_opt_span(&mut self, span: Option<Span>, depth: usize) -> PrintRes {
        match span {
            None => self.write_nullary("none", depth),
            Some(s) => {
                self.begin_tagged("some", depth)?;
                self.push_byte(b' ')?;
                self.begin_tagged("SourceSpan", depth + 1)?;
                self.push_byte(b' ')?;
                self.write_u32(s.file)?;
                self.push_byte(b' ')?;
                self.write_u32(s.start)?;
                self.push_byte(b' ')?;
                self.write_u32(s.end)?;
                self.push_str("))")
            }
        }
    }

    fn write_opt_string(&mut self, s: Option<&str>, depth: usize) -> PrintRes {
        match s {
            None => self.write_nullary("none", depth),
            Some(text) => {
                self.begin_tagged("some", depth)?;
                self.push_byte(b' ')?;
                self.write_string(text)?;
                self.push_byte(b')')
            }
        }
    }

    fn write_opt_u32(&mut self, v: Option<u32>, depth: usize) -> PrintRes {
        match v {
            None => self.write_nullary("none", depth),
            Some(n) => {
                self.begin_tagged("some", depth)?;
                self.push_byte(b' ')?;
                self.write_u32(n)?;
                self.push_byte(b')')
            }
        }
    }

    fn write_opt_bool(&mut self, v: Option<bool>, depth: usize) -> PrintRes {
        match v {
            None => self.write_nullary("none", depth),
            Some(b) => {
                self.begin_tagged("some", depth)?;
                self.push_byte(b' ')?;
                self.write_bool(b)?;
                self.push_byte(b')')
            }
        }
    }

    fn write_opt_natural(&mut self, v: Option<&CoreNatural>, depth: usize) -> PrintRes {
        match v {
            None => self.write_nullary("none", depth),
            Some(n) => {
                self.begin_tagged("some", depth)?;
                self.push_byte(b' ')?;
                self.write_natural(n)?;
                self.push_byte(b')')
            }
        }
    }

    fn write_body_meta(&mut self, body: &BodyMeta, depth: usize) -> PrintRes {
        let cd = depth + 1;
        self.begin_tagged("BodyMeta", depth)?;
        self.push_byte(b' ')?;
        self.begin_list(body.spans.len(), cd)?;
        for (i, &sp) in body.spans.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_opt_span(sp, cd + 1)?;
        }
        self.push_str(") ")?;
        self.begin_list(body.params.len(), cd)?;
        for (i, p) in body.params.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_opt_string(p.as_deref(), cd + 1)?;
        }
        self.push_str(") ")?;
        self.begin_list(body.bindings.len(), cd)?;
        for (i, b) in body.bindings.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_tagged("BindingMeta", cd + 1)?;
            self.push_byte(b' ')?;
            self.write_u32(b.node)?;
            self.push_byte(b' ')?;
            self.write_u32(b.slot)?;
            self.push_byte(b' ')?;
            self.write_string(&b.name)?;
            self.push_byte(b')')?;
        }
        self.push_str(") ")?;
        self.begin_list(body.closures.len(), cd)?;
        for (i, c) in body.closures.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_untagged(cd + 1)?;
            self.write_u32(c.node)?;
            self.push_byte(b' ')?;
            self.write_string(&c.name)?;
            self.push_byte(b')')?;
        }
        self.push_str("))")
    }

    fn write_metadata(&mut self, meta: &Metadata, depth: usize) -> PrintRes {
        match meta {
            Metadata::NoSource => self.write_nullary("noSource", depth),
            Metadata::Source(m) => {
                if !m.file_bytes.is_empty()
                    && m.file_bytes
                        .iter()
                        .any(|raw| std::str::from_utf8(raw).is_err())
                {
                    return Err(CorePrintError::InvalidMetadata);
                }
                let cd = depth + 1;
                self.begin_tagged("Metadata", depth)?;
                self.push_byte(b' ')?;
                self.write_string_list(&m.files, cd)?;
                self.push_byte(b' ')?;

                self.begin_list(m.modules.len(), cd)?;
                for (i, mm) in m.modules.iter().enumerate() {
                    if i != 0 {
                        self.push_byte(b' ')?;
                    }
                    self.begin_tagged("ModuleMeta", cd + 1)?;
                    self.push_byte(b' ')?;
                    self.write_string(&mm.name)?;
                    self.push_byte(b' ')?;
                    self.write_u32_list(&mm.data, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_u32_list(&mm.funs, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_u32_list(&mm.consts, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.begin_list(mm.exposed_types.len(), cd + 2)?;
                    for (j, et) in mm.exposed_types.iter().enumerate() {
                        if j != 0 {
                            self.push_byte(b' ')?;
                        }
                        self.begin_untagged(cd + 3)?;
                        self.write_u32(et.index)?;
                        self.push_byte(b' ')?;
                        self.write_bool(et.contents_exposed)?;
                        self.push_byte(b')')?;
                    }
                    self.push_str(") ")?;
                    self.write_u32_list(&mm.exposed_funs, cd + 2)?;
                    self.push_byte(b')')?;
                }
                self.push_str(") ")?;

                self.begin_list(m.funs.len(), cd)?;
                for (i, fm) in m.funs.iter().enumerate() {
                    if i != 0 {
                        self.push_byte(b' ')?;
                    }
                    self.begin_tagged("FunMeta", cd + 1)?;
                    self.push_byte(b' ')?;
                    self.write_string(&fm.name)?;
                    self.push_byte(b' ')?;
                    self.write_opt_span(fm.span, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_opt_string(fm.text.as_deref(), cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_body_meta(&fm.body, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_opt_u32(fm.subject, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_opt_bool(fm.allows, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.begin_list(fm.lines.len(), cd + 2)?;
                    for (j, line) in fm.lines.iter().enumerate() {
                        if j != 0 {
                            self.push_byte(b' ')?;
                        }
                        self.begin_tagged("SpecLine", cd + 3)?;
                        self.push_byte(b' ')?;
                        self.write_opt_span(line.span, cd + 4)?;
                        self.push_byte(b' ')?;
                        self.write_string(&line.text)?;
                        self.push_byte(b')')?;
                    }
                    self.push_str("))")?;
                }
                self.push_str(") ")?;

                self.begin_list(m.consts.len(), cd)?;
                for (i, cm) in m.consts.iter().enumerate() {
                    if i != 0 {
                        self.push_byte(b' ')?;
                    }
                    self.begin_tagged("ConstMeta", cd + 1)?;
                    self.push_byte(b' ')?;
                    self.write_string(&cm.name)?;
                    self.push_byte(b' ')?;
                    self.write_opt_span(cm.span, cd + 2)?;
                    self.push_byte(b' ')?;
                    self.write_body_meta(&cm.body, cd + 2)?;
                    self.push_byte(b')')?;
                }
                self.push_str("))")
            }
        }
    }

    fn write_program(&mut self, p: &Program, depth: usize) -> PrintRes {
        let cd = depth + 1;
        self.begin_tagged("Program", depth)?;
        self.push_byte(b' ')?;

        self.begin_list(p.data.len(), cd)?;
        for (i, d) in p.data.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_tagged("DataDecl", cd + 1)?;
            self.push_byte(b' ')?;
            self.write_string(&d.name)?;
            self.push_byte(b' ')?;
            self.begin_list(d.ctors.len(), cd + 2)?;
            for (j, c) in d.ctors.iter().enumerate() {
                if j != 0 {
                    self.push_byte(b' ')?;
                }
                self.begin_tagged("Ctor", cd + 3)?;
                self.push_byte(b' ')?;
                self.write_string(&c.name)?;
                self.push_byte(b' ')?;
                self.write_params(&c.fields, cd + 4)?;
                self.push_byte(b')')?;
            }
            self.push_str("))")?;
        }
        self.push_str(") ")?;

        self.begin_list(p.funs.len(), cd)?;
        for (i, f) in p.funs.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_tagged("FunDecl", cd + 1)?;
            self.push_byte(b' ')?;
            self.write_string(&f.name)?;
            self.push_byte(b' ')?;
            self.write_params(&f.params, cd + 2)?;
            self.push_byte(b' ')?;
            self.write_ty(f.ret, cd + 2)?;
            self.push_byte(b' ')?;
            self.write_expr(f.body, cd + 2)?;
            self.push_byte(b' ')?;
            self.write_string(&f.module)?;
            self.push_byte(b' ')?;
            self.write_nullary(f.kind.wire_name(), cd + 2)?;
            self.push_byte(b' ')?;
            self.write_natural(&f.const_count)?;
            self.push_byte(b')')?;
        }
        self.push_str(") ")?;

        self.begin_list(p.consts.len(), cd)?;
        for (i, c) in p.consts.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.begin_tagged("ConstDecl", cd + 1)?;
            self.push_byte(b' ')?;
            self.write_string(&c.name)?;
            self.push_byte(b' ')?;
            self.write_ty(c.ty, cd + 2)?;
            self.push_byte(b' ')?;
            self.write_expr(c.body, cd + 2)?;
            self.push_byte(b')')?;
        }
        self.push_str(") ")?;

        self.write_string(&p.entry)?;
        self.push_byte(b' ')?;
        self.write_metadata(&p.metadata, cd)?;
        self.push_byte(b')')
    }

    fn write_value(&mut self, root: ValueId, root_depth: usize) -> PrintRes {
        enum Task<'a> {
            Val(ValueId, usize),
            OpenUntagged(usize),
            OpenList(usize, usize),
            BindingPrefix(&'a str, usize),
            ClosureMid(&'a [Param], ExprId, usize),
            Space,
            Close,
        }

        let mut stack = vec![Task::Val(root, root_depth)];
        while let Some(task) = stack.pop() {
            match task {
                Task::Space => self.push_byte(b' ')?,
                Task::Close => self.push_byte(b')')?,
                Task::OpenUntagged(depth) => self.begin_untagged(depth)?,
                Task::OpenList(len, depth) => self.begin_list(len, depth)?,
                Task::BindingPrefix(name, depth) => {
                    self.begin_untagged(depth)?;
                    self.write_string(name)?;
                    self.push_byte(b' ')?;
                }
                Task::ClosureMid(params, body, depth) => {
                    self.push_byte(b' ')?;
                    self.write_params(params, depth)?;
                    self.push_byte(b' ')?;
                    self.write_expr(body, depth)?;
                    self.push_byte(b' ')?;
                }
                Task::Val(id, depth) => {
                    let val = self
                        .arena
                        .value_opt(id)
                        .ok_or(CorePrintError::InvalidArenaRef)?;
                    let cd = depth + 1;
                    match val {
                        Value::Int(n) => {
                            self.begin_tagged("int", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(n)?;
                            self.push_byte(b')')?;
                        }
                        Value::BigInt(n) => {
                            self.begin_tagged("bigInt", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(n)?;
                            self.push_byte(b')')?;
                        }
                        Value::Byte(n) => {
                            self.begin_tagged("byte", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(n)?;
                            self.push_byte(b')')?;
                        }
                        Value::Decimal(n) => {
                            self.begin_tagged("decimal", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(n)?;
                            self.push_byte(b')')?;
                        }
                        Value::Float(bits) => {
                            self.begin_tagged("float", depth)?;
                            self.push_byte(b' ')?;
                            self.write_bits(*bits)?;
                            self.push_byte(b')')?;
                        }
                        Value::Bool(b) => {
                            self.begin_tagged("bool", depth)?;
                            self.push_byte(b' ')?;
                            self.write_bool(*b)?;
                            self.push_byte(b')')?;
                        }
                        Value::Char(ch) => {
                            self.begin_tagged("char", depth)?;
                            self.push_byte(b' ')?;
                            self.write_char(*ch)?;
                            self.push_byte(b')')?;
                        }
                        Value::Text(s) => {
                            self.begin_tagged("text", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(s)?;
                            self.push_byte(b')')?;
                        }
                        Value::Bytes(bs) => {
                            self.begin_tagged("bytes", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer_list(bs, cd)?;
                            self.push_byte(b')')?;
                        }
                        Value::Unit => {
                            self.begin_tagged("unit", depth)?;
                            self.push_byte(b')')?;
                        }
                        Value::Time(n) => {
                            self.begin_tagged("time", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(n)?;
                            self.push_byte(b')')?;
                        }
                        Value::Duration(n) => {
                            self.begin_tagged("duration", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(n)?;
                            self.push_byte(b')')?;
                        }
                        Value::Range { start, end } => {
                            self.begin_tagged("range", depth)?;
                            self.push_byte(b' ')?;
                            self.write_integer(start)?;
                            self.push_byte(b' ')?;
                            self.write_integer(end)?;
                            self.push_byte(b')')?;
                        }
                        Value::Tuple(elems) => {
                            self.begin_tagged("tuple", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(elems.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &e) in elems.iter().enumerate().rev() {
                                stack.push(Task::Val(e, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Value::List(elems) => {
                            self.begin_tagged("list", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(elems.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &e) in elems.iter().enumerate().rev() {
                                stack.push(Task::Val(e, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Value::Set(elems) => {
                            self.begin_tagged("set", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(elems.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &e) in elems.iter().enumerate().rev() {
                                stack.push(Task::Val(e, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Value::Map(pairs) => {
                            self.begin_tagged("map", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(pairs.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &(k, v)) in pairs.iter().enumerate().rev() {
                                stack.push(Task::Close);
                                stack.push(Task::Val(v, cd + 2));
                                stack.push(Task::Space);
                                stack.push(Task::Val(k, cd + 2));
                                stack.push(Task::OpenUntagged(cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Value::Con { ctor, fields } => {
                            self.begin_tagged("con", depth)?;
                            self.push_byte(b' ')?;
                            self.write_string(ctor)?;
                            self.push_byte(b' ')?;
                            self.begin_list(fields.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, &f) in fields.iter().enumerate().rev() {
                                stack.push(Task::Val(f, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Value::Closure {
                            env,
                            params,
                            body,
                            consts,
                        } => {
                            self.begin_tagged("closure", depth)?;
                            self.push_byte(b' ')?;
                            self.begin_list(env.len(), cd)?;
                            stack.push(Task::Close);
                            stack.push(Task::Close);
                            for (i, b) in consts.iter().enumerate().rev() {
                                stack.push(Task::Close);
                                stack.push(Task::Val(b.value, cd + 2));
                                stack.push(Task::BindingPrefix(&b.name, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                            stack.push(Task::OpenList(consts.len(), cd));
                            stack.push(Task::ClosureMid(params, *body, cd));
                            stack.push(Task::Close);
                            for (i, b) in env.iter().enumerate().rev() {
                                stack.push(Task::Close);
                                stack.push(Task::Val(b.value, cd + 2));
                                stack.push(Task::BindingPrefix(&b.name, cd + 1));
                                if i != 0 {
                                    stack.push(Task::Space);
                                }
                            }
                        }
                        Value::Cap { cap, root, fake } => {
                            self.begin_tagged("cap", depth)?;
                            self.push_byte(b' ')?;
                            self.write_cap(*cap, cd)?;
                            self.push_byte(b' ')?;
                            self.write_opt_string(root.as_deref(), cd)?;
                            self.push_byte(b' ')?;
                            self.write_opt_natural(fake.as_ref(), cd)?;
                            self.push_byte(b')')?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn write_values(&mut self, list: &[ValueId], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, &v) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_value(v, depth + 1)?;
        }
        self.push_byte(b')')
    }

    fn write_random_state(&mut self, r: &RandomState, depth: usize) -> PrintRes {
        self.begin_tagged("RandomState", depth)?;
        self.push_byte(b' ')?;
        self.write_bits(r.s0)?;
        self.push_byte(b' ')?;
        self.write_bits(r.s1)?;
        self.push_byte(b' ')?;
        self.write_bits(r.s2)?;
        self.push_byte(b' ')?;
        self.write_bits(r.s3)?;
        self.push_byte(b')')
    }

    fn write_cap_state(&mut self, s: &CapState, depth: usize) -> PrintRes {
        let cd = depth + 1;
        self.begin_tagged("CapState", depth)?;
        self.push_byte(b' ')?;
        self.write_string_list(&s.args, cd)?;
        self.push_byte(b' ')?;
        self.write_string_pairs(&s.env, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&s.stdin, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&s.stdout, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&s.stderr, cd)?;
        self.push_byte(b' ')?;
        self.write_string_pairs(&s.files, cd)?;
        self.push_byte(b' ')?;
        self.write_integer(&s.now)?;
        self.push_byte(b' ')?;
        self.write_random_state(&s.random, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&s.folders, cd)?;
        self.push_byte(b')')
    }

    fn write_cap_states(&mut self, list: &[CapState], depth: usize) -> PrintRes {
        self.begin_list(list.len(), depth)?;
        for (i, s) in list.iter().enumerate() {
            if i != 0 {
                self.push_byte(b' ')?;
            }
            self.write_cap_state(s, depth + 1)?;
        }
        self.push_byte(b')')
    }

    fn write_world(&mut self, w: &World, depth: usize) -> PrintRes {
        let cd = depth + 1;
        self.begin_tagged("World", depth)?;
        self.push_byte(b' ')?;
        self.write_string_list(&w.args, cd)?;
        self.push_byte(b' ')?;
        self.write_string_pairs(&w.env, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&w.stdin, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&w.stdout, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&w.stderr, cd)?;
        self.push_byte(b' ')?;
        self.write_string_pairs(&w.files, cd)?;
        self.push_byte(b' ')?;
        self.write_integer(&w.now)?;
        self.push_byte(b' ')?;
        self.write_random_state(&w.random, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&w.folders, cd)?;
        self.push_byte(b' ')?;
        self.write_cap_states(&w.fakes, cd)?;
        self.push_byte(b')')
    }

    fn write_bug(&mut self, bug: &Bug, depth: usize) -> PrintRes {
        match bug {
            Bug::Overflow(d) => {
                self.begin_tagged("overflow", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Bug::DivByZero => self.begin_tagged("divByZero", depth)?,
            Bug::Stop(d) => {
                self.begin_tagged("stop", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Bug::Outside(d) => {
                self.begin_tagged("outside", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Bug::RepeatedKey => self.begin_tagged("repeatedKey", depth)?,
            Bug::FileFolderConflict(d) => {
                self.begin_tagged("fileFolderConflict", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Bug::FilePathInvalid(d) => {
                self.begin_tagged("filePathInvalid", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
        }
        self.push_byte(b')')
    }

    fn write_outcome(&mut self, o: &Outcome, depth: usize) -> PrintRes {
        let cd = depth + 1;
        match o {
            Outcome::Ok { value, world } => {
                self.begin_tagged("ok", depth)?;
                self.push_byte(b' ')?;
                self.write_value(*value, cd)?;
                self.push_byte(b' ')?;
                self.write_world(world, cd)?;
            }
            Outcome::Stopped { bug, world } => {
                self.begin_tagged("stopped", depth)?;
                self.push_byte(b' ')?;
                self.write_bug(bug, cd)?;
                self.push_byte(b' ')?;
                self.write_world(world, cd)?;
            }
            Outcome::Failed { detail, world } => {
                self.begin_tagged("failed", depth)?;
                self.push_byte(b' ')?;
                self.write_string(detail)?;
                self.push_byte(b' ')?;
                self.write_world(world, cd)?;
            }
            Outcome::Jumped {
                name,
                values,
                world,
            } => {
                self.begin_tagged("jumped", depth)?;
                self.push_byte(b' ')?;
                self.write_string(name)?;
                self.push_byte(b' ')?;
                self.write_values(values, cd)?;
                self.push_byte(b' ')?;
                self.write_world(world, cd)?;
            }
            Outcome::Wrong(d) => {
                self.begin_tagged("wrong", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Outcome::OutOfFuel => {
                self.begin_tagged("outOfFuel", depth)?;
            }
        }
        self.push_byte(b')')
    }

    fn write_effects(&mut self, e: &Effects, depth: usize) -> PrintRes {
        let cd = depth + 1;
        self.begin_tagged("effects", depth)?;
        self.push_byte(b' ')?;
        self.write_string_list(&e.stdout, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&e.stderr, cd)?;
        self.push_byte(b' ')?;
        self.write_string_pairs(&e.files, cd)?;
        self.push_byte(b' ')?;
        self.write_string_list(&e.folders, cd)?;
        self.push_byte(b' ')?;
        self.write_cap_states(&e.fakes, cd)?;
        self.push_byte(b')')
    }

    fn write_report(&mut self, r: &Report, depth: usize) -> PrintRes {
        let cd = depth + 1;
        match r {
            Report::Returned { value, effects } => {
                self.begin_tagged("returned", depth)?;
                self.push_byte(b' ')?;
                self.write_string(value)?;
                self.push_byte(b' ')?;
                self.write_effects(effects, cd)?;
            }
            Report::Stopped { bug, effects } => {
                self.begin_tagged("stopped", depth)?;
                self.push_byte(b' ')?;
                self.write_bug(bug, cd)?;
                self.push_byte(b' ')?;
                self.write_effects(effects, cd)?;
            }
            Report::Failed { detail, effects } => {
                self.begin_tagged("failed", depth)?;
                self.push_byte(b' ')?;
                self.write_string(detail)?;
                self.push_byte(b' ')?;
                self.write_effects(effects, cd)?;
            }
            Report::OutOfFuel => self.begin_tagged("outOfFuel", depth)?,
            Report::Wrong(d) => {
                self.begin_tagged("wrong", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Report::ParseError(d) => {
                self.begin_tagged("parseError", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Report::IllTyped(d) => {
                self.begin_tagged("illTyped", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Report::InvalidRun(d) => {
                self.begin_tagged("invalidRun", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
            Report::IoError(d) => {
                self.begin_tagged("ioError", depth)?;
                self.push_byte(b' ')?;
                self.write_string(d)?;
            }
        }
        self.push_byte(b')')
    }

    fn write_selection(&mut self, sel: &Selection, depth: usize) -> PrintRes {
        match sel {
            Selection::Entry(args) => {
                self.begin_tagged("entry", depth)?;
                self.push_byte(b' ')?;
                self.write_values(args, depth + 1)?;
            }
            Selection::Test(name) => {
                self.begin_tagged("test", depth)?;
                self.push_byte(b' ')?;
                self.write_string(name)?;
            }
        }
        self.push_byte(b')')
    }

    fn write_run(&mut self, run: &Run, depth: usize) -> PrintRes {
        let cd = depth + 1;
        self.begin_tagged("Run", depth)?;
        self.push_byte(b' ')?;
        self.write_program(&run.program, cd)?;
        self.push_byte(b' ')?;
        self.write_world(&run.world, cd)?;
        self.push_byte(b' ')?;
        self.write_selection(&run.selection, cd)?;
        self.push_byte(b' ')?;
        self.write_natural(&run.fuel)?;
        self.push_byte(b')')
    }

    fn write_document(&mut self, doc: &CoreDocument) -> PrintRes {
        self.push_str("(core ")?;
        self.push_str(MO_CORE_TEXT_VERSION)?;
        self.push_byte(b' ')?;
        let depth = 2;
        match doc {
            CoreDocument::Type(ty) => self.write_ty(*ty, depth)?,
            CoreDocument::Cap(cap) => self.write_cap(*cap, depth)?,
            CoreDocument::Literal(lit) => self.write_lit(lit, depth)?,
            CoreDocument::Primitive(prim) => self.write_prim(prim, depth)?,
            CoreDocument::Expr(expr) => self.write_expr(*expr, depth)?,
            CoreDocument::Program(prog) => self.write_program(prog, depth)?,
            CoreDocument::Value(val) => self.write_value(*val, depth)?,
            CoreDocument::World(w) => self.write_world(w, depth)?,
            CoreDocument::Bug(b) => self.write_bug(b, depth)?,
            CoreDocument::Outcome(o) => self.write_outcome(o, depth)?,
            CoreDocument::Effects(e) => self.write_effects(e, depth)?,
            CoreDocument::Report(r) => self.write_report(r, depth)?,
            CoreDocument::Selection(s) => self.write_selection(s, depth)?,
            CoreDocument::Run(run) => self.write_run(run, depth)?,
            CoreDocument::CapState(cs) => self.write_cap_state(cs, depth)?,
            CoreDocument::RandomState(rs) => self.write_random_state(rs, depth)?,
        }
        self.push_str(")\n")?;
        match doc {
            CoreDocument::Program(prog) if !metadata_valid(self.arena, prog) => {
                return Err(CorePrintError::InvalidMetadata);
            }
            CoreDocument::Run(run) if !metadata_valid(self.arena, &run.program) => {
                return Err(CorePrintError::InvalidMetadata);
            }
            _ => {}
        }
        Ok(())
    }
}

pub fn print_document(arena: &CoreArena, doc: &CoreDocument) -> Result<String, CorePrintError> {
    let mut printer = Printer::new(arena);
    printer.write_document(doc)?;
    String::from_utf8(printer.out).map_err(|_| CorePrintError::LimitExceeded)
}

pub fn print_program(arena: &CoreArena, program: &Program) -> Result<String, CorePrintError> {
    let mut printer = Printer::new(arena);
    printer.push_str("(core ")?;
    printer.push_str(MO_CORE_TEXT_VERSION)?;
    printer.push_byte(b' ')?;
    printer.write_program(program, 2)?;
    printer.push_str(")\n")?;
    if !metadata_valid(arena, program) {
        return Err(CorePrintError::InvalidMetadata);
    }
    String::from_utf8(printer.out).map_err(|_| CorePrintError::LimitExceeded)
}

pub fn print_run(arena: &CoreArena, run: &Run) -> Result<String, CorePrintError> {
    let mut printer = Printer::new(arena);
    printer.push_str("(core ")?;
    printer.push_str(MO_CORE_TEXT_VERSION)?;
    printer.push_byte(b' ')?;
    printer.write_run(run, 2)?;
    printer.push_str(")\n")?;
    if !metadata_valid(arena, &run.program) {
        return Err(CorePrintError::InvalidMetadata);
    }
    String::from_utf8(printer.out).map_err(|_| CorePrintError::LimitExceeded)
}
