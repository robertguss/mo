use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};

use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::MO_LIMIT_COLLECTION_SIZE;
use mo_heap::{Heap, ScratchGuard, Value};

use crate::{PrimError, check_value_bytes_fit, make_record};

const MAX_JSON_DEPTH: usize = 128;

const TOK_NULL: u32 = 0;
const TOK_BOOL: u32 = 1;
const TOK_NUMBER: u32 = 2;
const TOK_STRING: u32 = 3;
const TOK_ARRAY: u32 = 4;
const TOK_OBJECT: u32 = 5;

const PROB_UNEXPECTED_END: u32 = 0;
const PROB_UNEXPECTED: u32 = 1;
const PROB_BAD_NUMBER: u32 = 2;
const PROB_BAD_ESCAPE: u32 = 3;
const PROB_DUPLICATE_KEY: u32 = 4;
const PROB_TOO_DEEP: u32 = 5;

#[derive(Debug, PartialEq, Eq)]
enum RawToken<'a> {
    Null,
    Bool(bool),
    Number(&'a str),
    String(Cow<'a, str>),
    Array(usize),
    Object(usize),
}

enum KeySet<'a> {
    Small(Vec<Cow<'a, str>>),
    Large(HashSet<Cow<'a, str>>),
}

impl<'a> KeySet<'a> {
    fn new() -> Self {
        Self::Small(Vec::new())
    }

    fn insert(&mut self, key: Cow<'a, str>) -> bool {
        match self {
            Self::Small(items) => {
                if items
                    .iter()
                    .any(|existing| existing.as_ref() == key.as_ref())
                {
                    return false;
                }
                if items.len() < 16 {
                    items.push(key);
                    return true;
                }
                let mut set = HashSet::with_capacity(items.len() + 1);
                for existing in items.drain(..) {
                    set.insert(existing);
                }
                let inserted = set.insert(key);
                *self = Self::Large(set);
                inserted
            }
            Self::Large(set) => set.insert(key),
        }
    }
}

enum ContainerFrame<'a> {
    Array {
        tag_slot: usize,
        count: usize,
    },
    Object {
        tag_slot: usize,
        count: usize,
        keys: KeySet<'a>,
    },
}

enum ParseFailure {
    Syntax(ParseErr),
    Prim(PrimError),
}

impl From<ParseErr> for ParseFailure {
    fn from(err: ParseErr) -> Self {
        Self::Syntax(err)
    }
}

impl From<PrimError> for ParseFailure {
    fn from(err: PrimError) -> Self {
        Self::Prim(err)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParseErr {
    UnexpectedEnd(usize),
    Unexpected(usize, char),
    BadNumber(usize),
    BadEscape(usize),
    DuplicateKey(usize, String),
    TooDeep(usize),
}

impl ParseErr {
    fn byte_offset(&self) -> usize {
        match *self {
            Self::UnexpectedEnd(at)
            | Self::Unexpected(at, _)
            | Self::BadNumber(at)
            | Self::BadEscape(at)
            | Self::DuplicateKey(at, _)
            | Self::TooDeep(at) => at,
        }
    }
}

pub(crate) fn quote_json_string(
    s: &str,
    scratch: Option<&mut ScratchGuard<'_>>,
) -> Result<String, PrimError> {
    let bytes = s.as_bytes();
    let first_special = bytes
        .iter()
        .position(|&b| b < 0x20 || b == b'"' || b == b'\\');

    let Some(first) = first_special else {
        let total = bytes
            .len()
            .checked_add(2)
            .ok_or(PrimError::OutOfMemory(Some(
                "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
            )))?;
        check_value_bytes_fit(total)?;
        if let Some(guard) = scratch {
            guard.charge(total)?;
        }
        let mut out = String::with_capacity(total);
        out.push('"');
        out.push_str(s);
        out.push('"');
        return Ok(out);
    };

    let mut total: usize = 2 + first;
    for &b in &bytes[first..] {
        let extra = match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0C => 2,
            0x00..=0x1F => 6,
            _ => 1,
        };
        total = total.checked_add(extra).ok_or(PrimError::OutOfMemory(Some(
            "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
        )))?;
        check_value_bytes_fit(total)?;
    }

    if let Some(guard) = scratch {
        guard.charge(total)?;
    }
    let mut out = String::with_capacity(total);
    out.push('"');
    let mut chunk_start = 0usize;
    let mut i = first;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == b'"' || b == b'\\' {
            if chunk_start < i {
                out.push_str(&s[chunk_start..i]);
            }
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                0x08 => out.push_str("\\b"),
                0x0C => out.push_str("\\f"),
                _ => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let esc = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[usize::from(b >> 4)],
                        HEX[usize::from(b & 0x0F)],
                    ];
                    if let Ok(esc_str) = std::str::from_utf8(&esc) {
                        out.push_str(esc_str);
                    }
                }
            }
            i += 1;
            chunk_start = i;
        } else {
            i += 1;
        }
    }
    if chunk_start < bytes.len() {
        out.push_str(&s[chunk_start..]);
    }
    out.push('"');
    Ok(out)
}

#[inline]
fn skip_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() {
        match bytes[pos] {
            b' ' | b'\t' | b'\n' | b'\r' => pos += 1,
            _ => break,
        }
    }
    pos
}

#[inline]
fn first_char_at(s: &str, byte_pos: usize) -> char {
    s[byte_pos..].chars().next().unwrap_or('\0')
}

fn byte_offset_to_line_col(s: &str, byte_offset: usize) -> (i64, i64) {
    let mut line: i64 = 1;
    let mut col: i64 = 1;
    for ch in s[..byte_offset].chars() {
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn hex_val(ch: char) -> Option<u32> {
    match ch {
        '0'..='9' => Some(u32::from(ch as u8 - b'0')),
        'a'..='f' => Some(u32::from(ch as u8 - b'a' + 10)),
        'A'..='F' => Some(u32::from(ch as u8 - b'A' + 10)),
        _ => None,
    }
}

fn read_hex4(s: &str, start: usize, esc_pos: usize) -> Result<(u32, usize), ParseErr> {
    let mut iter = s[start..].chars();
    let mut val = 0u32;
    let mut consumed = 0usize;
    for _ in 0..4 {
        let Some(ch) = iter.next() else {
            return Err(ParseErr::UnexpectedEnd(s.len()));
        };
        let Some(d) = hex_val(ch) else {
            return Err(ParseErr::BadEscape(esc_pos));
        };
        val = (val << 4) | d;
        consumed += ch.len_utf8();
    }
    Ok((val, start + consumed))
}

fn parse_string(s: &str, quote_pos: usize) -> Result<(Cow<'_, str>, usize), ParseErr> {
    let bytes = s.as_bytes();
    let start = quote_pos + 1;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Ok((Cow::Borrowed(&s[start..i]), i + 1));
        }
        if b == b'\\' {
            break;
        }
        if b < 0x20 {
            return Err(ParseErr::Unexpected(i, char::from(b)));
        }
        i += 1;
    }
    if i >= bytes.len() {
        return Err(ParseErr::UnexpectedEnd(bytes.len()));
    }

    let mut out = String::with_capacity(i - start + 16);
    out.push_str(&s[start..i]);
    let mut chunk_start = i;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            if chunk_start < i {
                out.push_str(&s[chunk_start..i]);
            }
            return Ok((Cow::Owned(out), i + 1));
        }
        if b == b'\\' {
            if chunk_start < i {
                out.push_str(&s[chunk_start..i]);
            }
            let esc_pos = i;
            let Some(&esc) = bytes.get(i + 1) else {
                return Err(ParseErr::UnexpectedEnd(bytes.len()));
            };
            match esc {
                b'"' => {
                    out.push('"');
                    i += 2;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'/' => {
                    out.push('/');
                    i += 2;
                }
                b'b' => {
                    out.push('\u{0008}');
                    i += 2;
                }
                b'f' => {
                    out.push('\u{000C}');
                    i += 2;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                }
                b'u' => {
                    let (code, after_hi) = read_hex4(s, i + 2, esc_pos)?;
                    if (0xD800..0xDC00).contains(&code) {
                        if bytes.get(after_hi) != Some(&b'\\')
                            || bytes.get(after_hi + 1) != Some(&b'u')
                        {
                            return Err(ParseErr::BadEscape(esc_pos));
                        }
                        let (low, after_lo) = read_hex4(s, after_hi + 2, esc_pos)?;
                        if !(0xDC00..0xE000).contains(&low) {
                            return Err(ParseErr::BadEscape(esc_pos));
                        }
                        let scalar = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                        let Some(ch) = char::from_u32(scalar) else {
                            return Err(ParseErr::BadEscape(esc_pos));
                        };
                        out.push(ch);
                        i = after_lo;
                    } else {
                        let Some(ch) = char::from_u32(code) else {
                            return Err(ParseErr::BadEscape(esc_pos));
                        };
                        out.push(ch);
                        i = after_hi;
                    }
                }
                _ => return Err(ParseErr::BadEscape(esc_pos)),
            }
            chunk_start = i;
        } else if b < 0x20 {
            return Err(ParseErr::Unexpected(i, char::from(b)));
        } else {
            i += 1;
        }
    }
    Err(ParseErr::UnexpectedEnd(bytes.len()))
}

fn match_word(s: &str, start: usize, word: &[u8]) -> Result<usize, ParseErr> {
    let bytes = s.as_bytes();
    let mut pos = start;
    for &wanted in word {
        match bytes.get(pos) {
            Some(&got) if got == wanted => pos += 1,
            Some(_) => return Err(ParseErr::Unexpected(pos, first_char_at(s, pos))),
            None => return Err(ParseErr::UnexpectedEnd(bytes.len())),
        }
    }
    Ok(pos)
}

fn consume_digits(bytes: &[u8], from: usize) -> Result<usize, ParseErr> {
    if !bytes.get(from).is_some_and(u8::is_ascii_digit) {
        return Err(ParseErr::BadNumber(from));
    }
    let mut at = from + 1;
    while bytes.get(at).is_some_and(u8::is_ascii_digit) {
        at += 1;
    }
    Ok(at)
}

fn parse_number(s: &str, start: usize) -> Result<(&str, usize), ParseErr> {
    let bytes = s.as_bytes();
    let mut at = start;
    if bytes.get(at) == Some(&b'-') {
        at += 1;
    }
    if bytes.get(at) == Some(&b'0') {
        at += 1;
    } else {
        at = consume_digits(bytes, at)?;
    }
    if bytes.get(at) == Some(&b'.') {
        at = consume_digits(bytes, at + 1)?;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        at = consume_digits(bytes, at)?;
    }
    if bytes.get(at).is_some_and(u8::is_ascii_digit) {
        return Err(ParseErr::BadNumber(at));
    }
    Ok((&s[start..at], at))
}

fn push_token<'a>(
    tokens: &mut Vec<RawToken<'a>>,
    token: RawToken<'a>,
    scratch: &mut ScratchGuard<'_>,
) -> Result<(), PrimError> {
    if (tokens.len() as u64) >= MO_LIMIT_COLLECTION_SIZE {
        return Err(PrimError::OutOfMemory(None));
    }
    let extra_owned = match &token {
        RawToken::String(Cow::Owned(s)) => s.len(),
        _ => 0,
    };
    scratch.charge(std::mem::size_of::<RawToken<'a>>().saturating_add(extra_owned))?;
    tokens.push(token);
    Ok(())
}

fn parse_document_tokens<'a>(
    s: &'a str,
    scratch: &mut ScratchGuard<'_>,
) -> Result<Vec<RawToken<'a>>, ParseFailure> {
    let bytes = s.as_bytes();
    let mut pos = skip_ws(bytes, 0);
    let mut tokens: Vec<RawToken<'_>> = Vec::new();
    let mut stack: Vec<ContainerFrame<'_>> = Vec::new();

    loop {
        let Some(&b) = bytes.get(pos) else {
            return Err(ParseErr::UnexpectedEnd(bytes.len()).into());
        };
        match b {
            b'"' => {
                let (cow, next) = parse_string(s, pos)?;
                check_value_bytes_fit(cow.len())?;
                push_token(&mut tokens, RawToken::String(cow), scratch)?;
                pos = next;
            }
            b'n' => {
                pos = match_word(s, pos, b"null")?;
                push_token(&mut tokens, RawToken::Null, scratch)?;
            }
            b't' => {
                pos = match_word(s, pos, b"true")?;
                push_token(&mut tokens, RawToken::Bool(true), scratch)?;
            }
            b'f' => {
                pos = match_word(s, pos, b"false")?;
                push_token(&mut tokens, RawToken::Bool(false), scratch)?;
            }
            b'-' | b'0'..=b'9' => {
                let (num, next) = parse_number(s, pos)?;
                check_value_bytes_fit(num.len())?;
                push_token(&mut tokens, RawToken::Number(num), scratch)?;
                pos = next;
            }
            b'[' => {
                if stack.len() >= MAX_JSON_DEPTH {
                    return Err(ParseErr::TooDeep(pos).into());
                }
                let tag_slot = tokens.len();
                push_token(&mut tokens, RawToken::Array(0), scratch)?;
                let after = skip_ws(bytes, pos + 1);
                if bytes.get(after) == Some(&b']') {
                    pos = after + 1;
                } else {
                    stack.push(ContainerFrame::Array { tag_slot, count: 0 });
                    pos = after;
                    continue;
                }
            }
            b'{' => {
                if stack.len() >= MAX_JSON_DEPTH {
                    return Err(ParseErr::TooDeep(pos).into());
                }
                let tag_slot = tokens.len();
                push_token(&mut tokens, RawToken::Object(0), scratch)?;
                let after = skip_ws(bytes, pos + 1);
                if bytes.get(after) == Some(&b'}') {
                    pos = after + 1;
                } else {
                    if after >= bytes.len() {
                        return Err(ParseErr::UnexpectedEnd(bytes.len()).into());
                    }
                    if bytes[after] != b'"' {
                        return Err(ParseErr::Unexpected(after, first_char_at(s, after)).into());
                    }
                    let (key_cow, after_key) = parse_string(s, after)?;
                    check_value_bytes_fit(key_cow.len())?;
                    scratch
                        .charge(key_cow.len().saturating_add(32))
                        .map_err(PrimError::from)?;
                    let mut keys = KeySet::new();
                    keys.insert(key_cow.clone());
                    push_token(&mut tokens, RawToken::String(key_cow), scratch)?;
                    let colon = skip_ws(bytes, after_key);
                    if colon >= bytes.len() {
                        return Err(ParseErr::UnexpectedEnd(bytes.len()).into());
                    }
                    if bytes[colon] != b':' {
                        return Err(ParseErr::Unexpected(colon, first_char_at(s, colon)).into());
                    }
                    stack.push(ContainerFrame::Object {
                        tag_slot,
                        count: 0,
                        keys,
                    });
                    pos = skip_ws(bytes, colon + 1);
                    continue;
                }
            }
            _ => return Err(ParseErr::Unexpected(pos, first_char_at(s, pos)).into()),
        }

        loop {
            let Some(frame) = stack.last_mut() else {
                let end = skip_ws(bytes, pos);
                if end < bytes.len() {
                    return Err(ParseErr::Unexpected(end, first_char_at(s, end)).into());
                }
                return Ok(tokens);
            };
            match frame {
                ContainerFrame::Array { tag_slot, count } => {
                    *count += 1;
                    let next = skip_ws(bytes, pos);
                    match bytes.get(next) {
                        Some(&b',') => {
                            pos = skip_ws(bytes, next + 1);
                            break;
                        }
                        Some(&b']') => {
                            tokens[*tag_slot] = RawToken::Array(*count);
                            pos = next + 1;
                            stack.pop();
                        }
                        Some(_) => {
                            return Err(ParseErr::Unexpected(next, first_char_at(s, next)).into());
                        }
                        None => return Err(ParseErr::UnexpectedEnd(bytes.len()).into()),
                    }
                }
                ContainerFrame::Object {
                    tag_slot,
                    count,
                    keys,
                } => {
                    *count += 1;
                    let next = skip_ws(bytes, pos);
                    match bytes.get(next) {
                        Some(&b',') => {
                            let key_pos = skip_ws(bytes, next + 1);
                            if key_pos >= bytes.len() {
                                return Err(ParseErr::UnexpectedEnd(bytes.len()).into());
                            }
                            if bytes[key_pos] != b'"' {
                                return Err(ParseErr::Unexpected(
                                    key_pos,
                                    first_char_at(s, key_pos),
                                )
                                .into());
                            }
                            let (key_cow, after_key) = parse_string(s, key_pos)?;
                            scratch
                                .charge(key_cow.len().saturating_add(32))
                                .map_err(PrimError::from)?;
                            if !keys.insert(key_cow.clone()) {
                                return Err(
                                    ParseErr::DuplicateKey(key_pos, key_cow.into_owned()).into()
                                );
                            }
                            check_value_bytes_fit(key_cow.len())?;
                            push_token(&mut tokens, RawToken::String(key_cow), scratch)?;
                            let colon = skip_ws(bytes, after_key);
                            if colon >= bytes.len() {
                                return Err(ParseErr::UnexpectedEnd(bytes.len()).into());
                            }
                            if bytes[colon] != b':' {
                                return Err(
                                    ParseErr::Unexpected(colon, first_char_at(s, colon)).into()
                                );
                            }
                            pos = skip_ws(bytes, colon + 1);
                            break;
                        }
                        Some(&b'}') => {
                            tokens[*tag_slot] = RawToken::Object(*count);
                            pos = next + 1;
                            stack.pop();
                        }
                        Some(_) => {
                            return Err(ParseErr::Unexpected(next, first_char_at(s, next)).into());
                        }
                        None => return Err(ParseErr::UnexpectedEnd(bytes.len()).into()),
                    }
                }
            }
        }
    }
}

fn encode_token(
    heap: &Heap,
    types: &TypeTable,
    token_ty: u32,
    tok: RawToken<'_>,
) -> Result<Value, PrimError> {
    match tok {
        RawToken::Null => Ok(heap.make_case(types, token_ty, TOK_NULL, Vec::new())?),
        RawToken::Bool(b) => Ok(heap.make_case(types, token_ty, TOK_BOOL, vec![Value::Bool(b)])?),
        RawToken::Number(s) => {
            let v = heap.alloc_text(s.to_owned())?;
            Ok(heap.make_case(types, token_ty, TOK_NUMBER, vec![v])?)
        }
        RawToken::String(s) => {
            let v = heap.alloc_text(s.into_owned())?;
            Ok(heap.make_case(types, token_ty, TOK_STRING, vec![v])?)
        }
        RawToken::Array(count) => {
            let n = i64::try_from(count).map_err(|_| PrimError::OutOfMemory(None))?;
            Ok(heap.make_case(types, token_ty, TOK_ARRAY, vec![Value::Int(n)])?)
        }
        RawToken::Object(count) => {
            let n = i64::try_from(count).map_err(|_| PrimError::OutOfMemory(None))?;
            Ok(heap.make_case(types, token_ty, TOK_OBJECT, vec![Value::Int(n)])?)
        }
    }
}

fn encode_problem(
    heap: &Heap,
    types: &TypeTable,
    problem_ty: u32,
    err: ParseErr,
) -> Result<Value, PrimError> {
    match err {
        ParseErr::UnexpectedEnd(_) => {
            Ok(heap.make_case(types, problem_ty, PROB_UNEXPECTED_END, Vec::new())?)
        }
        ParseErr::Unexpected(_, ch) => {
            Ok(heap.make_case(types, problem_ty, PROB_UNEXPECTED, vec![Value::Char(ch)])?)
        }
        ParseErr::BadNumber(_) => {
            Ok(heap.make_case(types, problem_ty, PROB_BAD_NUMBER, Vec::new())?)
        }
        ParseErr::BadEscape(_) => {
            Ok(heap.make_case(types, problem_ty, PROB_BAD_ESCAPE, Vec::new())?)
        }
        ParseErr::DuplicateKey(_, key) => {
            check_value_bytes_fit(key.len())?;
            let key_val = heap.alloc_text(key)?;
            Ok(heap.make_case(types, problem_ty, PROB_DUPLICATE_KEY, vec![key_val])?)
        }
        ParseErr::TooDeep(_) => Ok(heap.make_case(types, problem_ty, PROB_TOO_DEEP, Vec::new())?),
    }
}

pub fn call(
    heap: &Heap,
    types: &TypeTable,
    prim: PrimId,
    result_ty: u32,
    args: &mut [Value],
) -> Result<Value, PrimError> {
    match prim {
        PrimId::JsonEscapeText => {
            let mut scratch = ScratchGuard::new(heap.budget());
            let quoted = quote_json_string(args[0].as_text(), Some(&mut scratch))?;
            drop(scratch);
            Ok(heap.alloc_text(quoted)?)
        }
        PrimId::JsonTokenize => {
            let src = args[0].as_text();
            let res_def = types.get(result_ty);
            let list_ty = res_def.cases[0].fields[0].ty;
            let token_ty = types.get(list_ty).parameters[0];
            let err_ty = res_def.cases[1].fields[0].ty;
            let problem_ty = types.get(err_ty).fields[2].ty;
            let mut scratch = ScratchGuard::new(heap.budget());
            match parse_document_tokens(src, &mut scratch) {
                Ok(raw_tokens) => {
                    let deque_bytes = raw_tokens
                        .len()
                        .saturating_mul(std::mem::size_of::<Value>());
                    scratch.charge(deque_bytes)?;
                    let mut out = VecDeque::with_capacity(raw_tokens.len());
                    for tok in raw_tokens {
                        out.push_back(encode_token(heap, types, token_ty, tok)?);
                    }
                    drop(scratch);
                    let list_val = heap.alloc_list(out)?;
                    Ok(heap.make_result(types, result_ty, Ok(list_val))?)
                }
                Err(ParseFailure::Prim(e)) => Err(e),
                Err(ParseFailure::Syntax(err)) => {
                    let (line, col) = byte_offset_to_line_col(src, err.byte_offset());
                    let problem = encode_problem(heap, types, problem_ty, err)?;
                    let json_err = make_record(
                        heap,
                        types,
                        err_ty,
                        vec![Value::Int(line), Value::Int(col), problem],
                    )?;
                    Ok(heap.make_result(types, result_ty, Err(json_err))?)
                }
            }
        }
        _ => Err(PrimError::UnimplementedPrim(prim)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_fast_and_escaped_paths() {
        assert_eq!(quote_json_string("hello", None).unwrap(), "\"hello\"");
        assert_eq!(
            quote_json_string("say \"hi\"\n", None).unwrap(),
            "\"say \\\"hi\\\"\\n\""
        );
        assert_eq!(
            quote_json_string("tab\tbell\u{7}/é", None).unwrap(),
            "\"tab\\tbell\\u0007/é\""
        );
        assert_eq!(
            quote_json_string("\u{1f}\u{0} \u{8}\u{c}\r\\", None).unwrap(),
            "\"\\u001f\\u0000 \\b\\f\\r\\\\\""
        );
    }

    #[test]
    fn parse_exact_error_positions_and_surrogates() {
        let heap = Heap::new(1024 * 1024);
        let check_err = |src: &str, want_line: i64, want_col: i64, want_err: ParseErr| {
            let mut scratch = ScratchGuard::new(heap.budget());
            let got = match parse_document_tokens(src, &mut scratch) {
                Err(ParseFailure::Syntax(err)) => {
                    let (l, c) = byte_offset_to_line_col(src, err.byte_offset());
                    Some((l, c, err))
                }
                _ => None,
            };
            assert_eq!(got, Some((want_line, want_col, want_err)), "input={src:?}");
        };

        check_err("", 1, 1, ParseErr::UnexpectedEnd(0));
        check_err("  \n ", 2, 2, ParseErr::UnexpectedEnd(4));
        check_err("tru", 1, 4, ParseErr::UnexpectedEnd(3));
        check_err("trux", 1, 4, ParseErr::Unexpected(3, 'x'));
        check_err("[1,]", 1, 4, ParseErr::Unexpected(3, ']'));
        check_err("{\"a\": 1,}", 1, 9, ParseErr::Unexpected(8, '}'));
        check_err("-01", 1, 3, ParseErr::BadNumber(2));
        check_err("01", 1, 2, ParseErr::BadNumber(1));
        check_err("\"\\ud834\"", 1, 2, ParseErr::BadEscape(1));
        check_err("\"\\u12", 1, 6, ParseErr::UnexpectedEnd(5));
        check_err(
            "[{\"a\": [1], \"b\": {\"a\": 2}, \"a\": 3}]",
            1,
            28,
            ParseErr::DuplicateKey(27, "a".to_owned()),
        );
        let deep_bad = format!("{}{{}}", "{\"a\":".repeat(128));
        check_err(&deep_bad, 1, 641, ParseErr::TooDeep(640));
    }

    #[test]
    fn parse_large_object_promotes_key_set() {
        let heap = Heap::new(1024 * 1024);
        let mut fields = Vec::new();
        for i in 0..25 {
            fields.push(format!("\"k{i}\":{i}"));
        }
        let ok_src = format!("{{{}}}", fields.join(","));
        let mut scratch = ScratchGuard::new(heap.budget());
        let tokens = parse_document_tokens(&ok_src, &mut scratch)
            .ok()
            .expect("25 distinct keys parse");
        assert_eq!(tokens.len(), 51);
        assert_eq!(tokens[0], RawToken::Object(25));

        let dup_src = format!("{{{},\"k3\":99}}", fields.join(","));
        assert!(matches!(
            parse_document_tokens(&dup_src, &mut scratch),
            Err(ParseFailure::Syntax(ParseErr::DuplicateKey(_, k))) if k == "k3"
        ));
    }

    #[test]
    fn tokenize_and_escape_enforce_heap_budget() {
        let tiny_heap = Heap::new(128);
        let mut scratch = ScratchGuard::new(tiny_heap.budget());
        let ctrl_heavy = "\u{0001}".repeat(64);
        assert!(matches!(
            quote_json_string(&ctrl_heavy, Some(&mut scratch)),
            Err(PrimError::OutOfMemory(_))
        ));
        let many_zeros = format!("[{}]", vec!["0"; 200].join(","));
        let mut scratch2 = ScratchGuard::new(tiny_heap.budget());
        assert!(matches!(
            parse_document_tokens(&many_zeros, &mut scratch2),
            Err(ParseFailure::Prim(PrimError::OutOfMemory(_)))
        ));
    }
}
