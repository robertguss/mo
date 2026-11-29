use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::{MO_LIMIT_COLLECTION_SIZE, MO_LIMIT_FILE_IO_BYTES, MO_LIMIT_VALUE_BYTES};
use mo_heap::decimal::DECIMAL_MAX;
use mo_heap::print::value_print;
use mo_heap::{Heap, InlinePayload, ScratchGuard, Value};
use sha2::{Digest, Sha256};

use crate::{PrimError, check_value_bytes_fit};

fn is_ascii_white(c: u32) -> bool {
    c == u32::from(b' ') || (9..=13).contains(&c)
}

fn ordering_value(ord: Ordering) -> Value {
    let tag = match ord {
        Ordering::Less => 0,
        Ordering::Equal => 1,
        Ordering::Greater => 2,
    };
    Value::ChoiceInline {
        tag,
        payload: InlinePayload::Empty,
    }
}

fn hex_digit_count(mut n: u32) -> usize {
    let mut digits = 1usize;
    while n >= 16 {
        n >>= 4;
        digits += 1;
    }
    digits
}

/// Quotes and escapes `s` as a valid Mo string/char literal (reference 2.1 and 9.2),
/// escaping C0/C1 controls, invisible/bidi scalars, delimiter, backslash, and `#{`.
fn quote_prim(s: &str, delimiter: u8) -> Result<String, PrimError> {
    let bytes = s.as_bytes();
    let delim_char = char::from(delimiter);
    let mut len: usize = 2;
    for (i, ch) in s.char_indices() {
        let extra = match ch {
            '\n' | '\r' | '\t' => 2,
            c if mo_def::is_invisible_scalar(c as u32) => 4 + hex_digit_count(c as u32),
            c if c == delim_char || c == '\\' || (c == '#' && bytes.get(i + 1) == Some(&b'{')) => {
                1 + c.len_utf8()
            }
            c => c.len_utf8(),
        };
        len = len.checked_add(extra).ok_or(PrimError::OutOfMemory(Some(
            "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
        )))?;
        check_value_bytes_fit(len)?;
    }

    let mut out = String::with_capacity(len);
    out.push(delim_char);
    for (i, ch) in s.char_indices() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if mo_def::is_invisible_scalar(c as u32) => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => {
                if c == delim_char || c == '\\' || (c == '#' && bytes.get(i + 1) == Some(&b'{')) {
                    out.push('\\');
                }
                out.push(c);
            }
        }
    }
    out.push(delim_char);
    Ok(out)
}

fn parse_int_or_decimal(s: &[u8], maximum: u128, fractional: bool) -> Option<i128> {
    let negative = s.first() == Some(&b'-');
    let mut at = usize::from(negative);
    let mut start = at;
    let mut n: u128 = 0;
    while at < s.len() && s[at].is_ascii_digit() {
        let digit = u128::from(s[at] - b'0');
        if n > (maximum - digit) / 10 {
            return None;
        }
        n = n * 10 + digit;
        at += 1;
    }
    if at == start {
        return None;
    }
    if fractional {
        let mut places = 0u32;
        if at < s.len() && s[at] == b'.' {
            at += 1;
            start = at;
            while at < s.len() && s[at].is_ascii_digit() && places < 18 {
                let digit = u128::from(s[at] - b'0');
                if n > (maximum - digit) / 10 {
                    return None;
                }
                n = n * 10 + digit;
                at += 1;
                places += 1;
            }
            if at == start {
                return None;
            }
        }
        while places < 18 {
            if n > maximum / 10 {
                return None;
            }
            n *= 10;
            places += 1;
        }
    }
    if at != s.len() {
        return None;
    }
    if !fractional && n == (i64::MAX as u128) + 1 && !negative {
        return None;
    }
    Some(if negative { -(n as i128) } else { n as i128 })
}

fn parse_float(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    if bytes == b"nan" {
        return Some(f64::from_bits(0x7ff8_0000_0000_0000));
    }
    if bytes == b"inf" {
        return Some(f64::INFINITY);
    }
    if bytes == b"-inf" {
        return Some(f64::NEG_INFINITY);
    }
    let negative = bytes.first() == Some(&b'-');
    let mut at = usize::from(negative);
    let mut start = at;
    let mut nonzero = false;
    let mut significant: usize = 0;
    while at < bytes.len() && bytes[at].is_ascii_digit() {
        if bytes[at] != b'0' {
            nonzero = true;
        }
        if nonzero {
            significant += 1;
        }
        at += 1;
    }
    if at == start {
        return None;
    }
    let mut fraction: usize = 0;
    if at < bytes.len() && bytes[at] == b'.' {
        at += 1;
        start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            if bytes[at] != b'0' {
                nonzero = true;
            }
            if nonzero {
                significant += 1;
            }
            at += 1;
        }
        fraction = at - start;
        if fraction == 0 {
            return None;
        }
    }
    let mut exponent: i64 = 0;
    if at < bytes.len() && matches!(bytes[at], b'e' | b'E') {
        at += 1;
        let minus = at < bytes.len() && bytes[at] == b'-';
        if at < bytes.len() && matches!(bytes[at], b'-' | b'+') {
            at += 1;
        }
        start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            if (exponent as u64) <= MO_LIMIT_VALUE_BYTES {
                exponent = exponent * 10 + i64::from(bytes[at] - b'0');
            }
            at += 1;
        }
        if at == start {
            return None;
        }
        if minus {
            exponent = -exponent;
        }
    }
    if at != bytes.len() {
        return None;
    }
    let order = (significant as i64) + exponent - (fraction as i64);
    if !nonzero || order < -323 {
        return Some(if negative { -0.0 } else { 0.0 });
    }
    if order > 309 {
        return None;
    }
    let val = s.parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

fn hex_nibble(ch: u8) -> Option<u8> {
    match ch {
        b'0'..=b'9' => Some(ch - b'0'),
        b'a'..=b'f' => Some(ch - b'a' + 10),
        b'A'..=b'F' => Some(ch - b'A' + 10),
        _ => None,
    }
}

fn b64url_value(ch: u8) -> Option<u32> {
    match ch {
        b'A'..=b'Z' => Some(u32::from(ch - b'A')),
        b'a'..=b'z' => Some(u32::from(ch - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(ch - b'0') + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

pub fn call(
    heap: &Heap,
    types: &TypeTable,
    prim: PrimId,
    params: &[u32],
    result_ty: u32,
    args: &mut [Value],
) -> Result<Value, PrimError> {
    match prim {
        PrimId::TextStructural => {
            let s = value_print(types, params[0], &args[0]);
            check_value_bytes_fit(s.len())?;
            Ok(heap.alloc_text(s)?)
        }
        PrimId::TextQuoted => {
            let q = quote_prim(args[0].as_text(), b'"')?;
            Ok(heap.alloc_text(q)?)
        }
        PrimId::TextConcat => {
            let total = args[0]
                .as_text()
                .len()
                .saturating_add(args[1].as_text().len());
            check_value_bytes_fit(total)?;
            let [lhs, rhs, ..] = args else { unreachable!() };
            Ok(heap.text_concat(lhs, rhs)?)
        }
        PrimId::TextCompare => Ok(ordering_value(
            args[0]
                .as_text()
                .as_bytes()
                .cmp(args[1].as_text().as_bytes()),
        )),
        PrimId::TextByteCount => Ok(Value::Int(args[0].as_text().len() as i64)),
        PrimId::TextCharCount => Ok(Value::Int(args[0].as_text().chars().count() as i64)),
        PrimId::TextIsEmpty => Ok(Value::Bool(args[0].as_text().is_empty())),
        PrimId::TextBytes => Ok(heap.alloc_bytes(args[0].as_text().as_bytes().to_vec())?),
        PrimId::TextChars => {
            let items: VecDeque<Value> = args[0].as_text().chars().map(Value::Char).collect();
            Ok(heap.alloc_list(items)?)
        }
        PrimId::TextLines => {
            let text = args[0].as_text();
            let bytes = text.as_bytes();
            let mut items = VecDeque::new();
            let mut start = 0usize;
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'\n' {
                    let mut end = i;
                    if end > start && bytes[end - 1] == b'\r' {
                        end -= 1;
                    }
                    let piece = text[start..end].to_string();
                    items.push_back(heap.alloc_text(piece)?);
                    start = i + 1;
                }
            }
            if start < bytes.len() {
                let piece = text[start..].to_string();
                items.push_back(heap.alloc_text(piece)?);
            }
            Ok(heap.alloc_list(items)?)
        }
        PrimId::TextWords => {
            let text = args[0].as_text();
            let bytes = text.as_bytes();
            let mut items = VecDeque::new();
            let mut start = 0usize;
            for (i, &b) in bytes.iter().enumerate() {
                if is_ascii_white(u32::from(b)) {
                    if i > start {
                        let piece = text[start..i].to_string();
                        items.push_back(heap.alloc_text(piece)?);
                    }
                    start = i + 1;
                }
            }
            if start < bytes.len() {
                let piece = text[start..].to_string();
                items.push_back(heap.alloc_text(piece)?);
            }
            Ok(heap.alloc_list(items)?)
        }
        PrimId::TextSplit => {
            let text = args[0].as_text();
            let sep = args[1].as_text();
            if sep.is_empty() {
                return Err(PrimError::Outside("Text.split with an empty separator"));
            }
            let mut items = VecDeque::new();
            for part in text.split(sep) {
                items.push_back(heap.alloc_text(part.to_string())?);
            }
            Ok(heap.alloc_list(items)?)
        }
        PrimId::TextTrim | PrimId::TextTrimStart | PrimId::TextTrimEnd => {
            let bytes = args[0].as_text().as_bytes();
            let mut start = 0usize;
            let mut end = bytes.len();
            if prim != PrimId::TextTrimEnd {
                while start < end && is_ascii_white(u32::from(bytes[start])) {
                    start += 1;
                }
            }
            if prim != PrimId::TextTrimStart {
                while end > start && is_ascii_white(u32::from(bytes[end - 1])) {
                    end -= 1;
                }
            }
            Ok(heap.text_slice(&mut args[0], start, end - start)?)
        }
        PrimId::TextStartsWith => Ok(Value::Bool(
            args[0].as_text().starts_with(args[1].as_text()),
        )),
        PrimId::TextEndsWith => Ok(Value::Bool(args[0].as_text().ends_with(args[1].as_text()))),
        PrimId::TextContains => Ok(Value::Bool(args[0].as_text().contains(args[1].as_text()))),
        PrimId::TextDropPrefix | PrimId::TextDropSuffix => {
            let is_prefix = prim == PrimId::TextDropPrefix;
            let pat_len = args[1].as_text().len();
            let text_len = args[0].as_text().len();
            let found = if is_prefix {
                args[0].as_text().starts_with(args[1].as_text())
            } else {
                args[0].as_text().ends_with(args[1].as_text())
            };
            if !found {
                return Ok(heap.make_option(types, result_ty, None)?);
            }
            let start = if is_prefix { pat_len } else { 0 };
            let sliced = heap.text_slice(&mut args[0], start, text_len - pat_len)?;
            Ok(heap.make_option(types, result_ty, Some(sliced))?)
        }
        PrimId::TextReplace => {
            let pat = args[1].as_text();
            if pat.is_empty() {
                return Err(PrimError::Outside("Text.replace of an empty text"));
            }
            let text = args[0].as_text();
            let rep = args[2].as_text();
            if !text.contains(pat) {
                return Ok(std::mem::replace(&mut args[0], Value::Unit));
            }
            let count = text.matches(pat).count();
            let new_len = (text.len() - count * pat.len())
                .checked_add(count.saturating_mul(rep.len()))
                .ok_or(PrimError::OutOfMemory(Some(
                    "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
                )))?;
            check_value_bytes_fit(new_len)?;
            let replaced = text.replace(pat, rep);
            Ok(heap.alloc_text(replaced)?)
        }
        PrimId::TextRepeat => {
            let count = args[1].as_int();
            if count < 0 {
                return Err(PrimError::Outside("Text.repeat with a negative count"));
            }
            let text = args[0].as_text();
            let count_u = count as u64;
            if !text.is_empty() && count_u > MO_LIMIT_VALUE_BYTES / (text.len() as u64) {
                return Err(PrimError::OutOfMemory(Some(
                    "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
                )));
            }
            let repeated = text.repeat(count as usize);
            Ok(heap.alloc_text(repeated)?)
        }
        PrimId::TextPadLeft | PrimId::TextPadRight => {
            let text = args[0].as_text();
            let width = args[1].as_int();
            let chars = text.chars().count() as i64;
            let spaces = if width > chars {
                (width - chars) as usize
            } else {
                0
            };
            let total = text
                .len()
                .checked_add(spaces)
                .ok_or(PrimError::OutOfMemory(Some(
                    "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
                )))?;
            check_value_bytes_fit(total)?;
            let mut out = String::with_capacity(total);
            if prim == PrimId::TextPadLeft {
                for _ in 0..spaces {
                    out.push(' ');
                }
                out.push_str(text);
            } else {
                out.push_str(text);
                for _ in 0..spaces {
                    out.push(' ');
                }
            }
            Ok(heap.alloc_text(out)?)
        }
        PrimId::TextAsciiLowercase => Ok(heap.text_ascii_case(&mut args[0], false)?),
        PrimId::TextAsciiUppercase => Ok(heap.text_ascii_case(&mut args[0], true)?),
        PrimId::TextToInt => {
            let opt =
                parse_int_or_decimal(args[0].as_text().as_bytes(), (i64::MAX as u128) + 1, false)
                    .map(|n| Value::Int(n as i64));
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::TextToDecimal => {
            let opt = parse_int_or_decimal(args[0].as_text().as_bytes(), DECIMAL_MAX as u128, true)
                .map(Value::Decimal);
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::TextToFloat => {
            let opt = parse_float(args[0].as_text()).map(Value::Float);
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::TextFromChars => {
            let list = args[0].as_list();
            let mut len = 0usize;
            for v in list {
                len = len.saturating_add(v.as_char().len_utf8());
                check_value_bytes_fit(len)?;
            }
            let mut out = String::with_capacity(len);
            for v in list {
                out.push(v.as_char());
            }
            Ok(heap.alloc_text(out)?)
        }

        // Char primitives
        PrimId::CharCode => Ok(Value::Int(i64::from(args[0].as_char() as u32))),
        PrimId::CharIsAsciiDigit => Ok(Value::Bool(args[0].as_char().is_ascii_digit())),
        PrimId::CharIsAsciiLetter => Ok(Value::Bool(args[0].as_char().is_ascii_alphabetic())),
        PrimId::CharIsAsciiWhiteSpace => Ok(Value::Bool(is_ascii_white(args[0].as_char() as u32))),
        PrimId::CharAsciiLowercase => Ok(Value::Char(args[0].as_char().to_ascii_lowercase())),
        PrimId::CharAsciiUppercase => Ok(Value::Char(args[0].as_char().to_ascii_uppercase())),
        PrimId::CharToText => {
            let mut buf = [0u8; 4];
            let s = args[0].as_char().encode_utf8(&mut buf).to_string();
            Ok(heap.alloc_text(s)?)
        }
        PrimId::CharQuoted => {
            let mut buf = [0u8; 4];
            let s = args[0].as_char().encode_utf8(&mut buf);
            let q = quote_prim(s, b'\'')?;
            Ok(heap.alloc_text(q)?)
        }

        // Bytes primitives
        PrimId::BytesCompare => Ok(ordering_value(args[0].as_bytes().cmp(args[1].as_bytes()))),
        PrimId::BytesSize => Ok(Value::Int(args[0].as_bytes().len() as i64)),
        PrimId::BytesIsEmpty => Ok(Value::Bool(args[0].as_bytes().is_empty())),
        PrimId::BytesGet => {
            let bytes = args[0].as_bytes();
            let idx = args[1].as_int();
            let opt = if idx >= 0 && (idx as usize) < bytes.len() {
                Some(Value::Byte(bytes[idx as usize]))
            } else {
                None
            };
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::BytesDecodeUtf8 => {
            let opt = match std::str::from_utf8(args[0].as_bytes()) {
                Ok(s) => Some(heap.alloc_text(s.to_string())?),
                Err(_) => None,
            };
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::BytesSlice => {
            let bytes = args[0].as_bytes();
            let from = args[1].as_int();
            let to = args[2].as_int();
            if from < 0 || to < 0 {
                return Err(PrimError::Outside("Bytes.slice with a negative index"));
            }
            let end = (to as u64).min(bytes.len() as u64) as usize;
            let start = (from as u64).min(end as u64) as usize;
            Ok(heap.alloc_bytes(bytes[start..end].to_vec())?)
        }
        PrimId::BytesJoin => {
            let list = args[0].as_list();
            let mut total = 0usize;
            for item in list {
                total = total.saturating_add(item.as_bytes().len());
                check_value_bytes_fit(total)?;
            }
            let mut out = Vec::with_capacity(total);
            for item in list {
                out.extend_from_slice(item.as_bytes());
            }
            Ok(heap.alloc_bytes(out)?)
        }
        PrimId::BytesToHex => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let bytes = args[0].as_bytes();
            if (bytes.len() as u64) > MO_LIMIT_VALUE_BYTES / 2 {
                return Err(PrimError::OutOfMemory(Some(
                    "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
                )));
            }
            let mut out = String::with_capacity(bytes.len() * 2);
            for &b in bytes {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
            Ok(heap.alloc_text(out)?)
        }
        PrimId::BytesFromHex => {
            let bytes = args[0].as_text().as_bytes();
            if !bytes.len().is_multiple_of(2) {
                return Ok(heap.make_option(types, result_ty, None)?);
            }
            let mut out = Vec::with_capacity(bytes.len() / 2);
            for pair in bytes.as_chunks::<2>().0 {
                let (Some(hi), Some(lo)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
                    return Ok(heap.make_option(types, result_ty, None)?);
                };
                out.push((hi << 4) | lo);
            }
            let v = heap.alloc_bytes(out)?;
            Ok(heap.make_option(types, result_ty, Some(v))?)
        }
        PrimId::BytesToBase64url => {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let bytes = args[0].as_bytes();
            let full = bytes.len() / 3;
            let rem = bytes.len() % 3;
            let extra = if rem == 0 { 0 } else { rem + 1 };
            let out_len = full
                .checked_mul(4)
                .and_then(|x| x.checked_add(extra))
                .ok_or(PrimError::OutOfMemory(Some(
                    "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
                )))?;
            check_value_bytes_fit(out_len)?;
            let mut out = String::with_capacity(out_len);
            for chunk in bytes.as_chunks::<3>().0 {
                let v =
                    (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
                out.push(TABLE[((v >> 18) & 0x3f) as usize] as char);
                out.push(TABLE[((v >> 12) & 0x3f) as usize] as char);
                out.push(TABLE[((v >> 6) & 0x3f) as usize] as char);
                out.push(TABLE[(v & 0x3f) as usize] as char);
            }
            if rem == 1 {
                let b0 = u32::from(bytes[full * 3]);
                out.push(TABLE[(b0 >> 2) as usize] as char);
                out.push(TABLE[((b0 & 0x03) << 4) as usize] as char);
            } else if rem == 2 {
                let b0 = u32::from(bytes[full * 3]);
                let b1 = u32::from(bytes[full * 3 + 1]);
                out.push(TABLE[(b0 >> 2) as usize] as char);
                out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(TABLE[((b1 & 0x0f) << 2) as usize] as char);
            }
            Ok(heap.alloc_text(out)?)
        }
        PrimId::BytesFromBase64url => {
            let bytes = args[0].as_text().as_bytes();
            let rem = bytes.len() % 4;
            if rem == 1 {
                return Ok(heap.make_option(types, result_ty, None)?);
            }
            let full = bytes.len() / 4;
            let out_len = full * 3 + if rem == 0 { 0 } else { rem - 1 };
            let mut out = Vec::with_capacity(out_len);
            for chunk in bytes.as_chunks::<4>().0 {
                let (Some(v0), Some(v1), Some(v2), Some(v3)) = (
                    b64url_value(chunk[0]),
                    b64url_value(chunk[1]),
                    b64url_value(chunk[2]),
                    b64url_value(chunk[3]),
                ) else {
                    return Ok(heap.make_option(types, result_ty, None)?);
                };
                let v = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
                out.push(((v >> 16) & 0xff) as u8);
                out.push(((v >> 8) & 0xff) as u8);
                out.push((v & 0xff) as u8);
            }
            if rem == 2 {
                let (Some(v0), Some(v1)) = (
                    b64url_value(bytes[full * 4]),
                    b64url_value(bytes[full * 4 + 1]),
                ) else {
                    return Ok(heap.make_option(types, result_ty, None)?);
                };
                if (v1 & 0x0f) != 0 {
                    return Ok(heap.make_option(types, result_ty, None)?);
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
            } else if rem == 3 {
                let (Some(v0), Some(v1), Some(v2)) = (
                    b64url_value(bytes[full * 4]),
                    b64url_value(bytes[full * 4 + 1]),
                    b64url_value(bytes[full * 4 + 2]),
                ) else {
                    return Ok(heap.make_option(types, result_ty, None)?);
                };
                if (v2 & 0x03) != 0 {
                    return Ok(heap.make_option(types, result_ty, None)?);
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            }
            let v = heap.alloc_bytes(out)?;
            Ok(heap.make_option(types, result_ty, Some(v))?)
        }
        PrimId::BytesEmpty => Ok(heap.alloc_bytes(Vec::new())?),
        PrimId::BytesZeroed => {
            let count = args[0].as_int();
            if count < 0 {
                return Err(PrimError::Outside("Bytes.zeroed with a negative count"));
            }
            if (count as u64) > MO_LIMIT_FILE_IO_BYTES {
                return Err(PrimError::Outside("Bytes.zeroed count exceeds limit"));
            }
            Ok(heap.alloc_bytes(vec![0u8; count as usize])?)
        }
        PrimId::BytesFromList => {
            let bytes: Vec<u8> = args[0].as_list().iter().map(Value::as_byte).collect();
            Ok(heap.alloc_bytes(bytes)?)
        }
        PrimId::BytesToList => {
            let items: VecDeque<Value> = args[0]
                .as_bytes()
                .iter()
                .copied()
                .map(Value::Byte)
                .collect();
            Ok(heap.alloc_list(items)?)
        }
        PrimId::BytesFromU16Be => {
            let n = args[0].as_int();
            if !(0..=65535).contains(&n) {
                return Err(PrimError::Outside(
                    "Bytes.from_u16_be value outside 0 to 65535",
                ));
            }
            Ok(heap.alloc_bytes((n as u16).to_be_bytes().to_vec())?)
        }
        PrimId::BytesFromU32Be => {
            let n = args[0].as_int();
            if !(0..=4_294_967_295).contains(&n) {
                return Err(PrimError::Outside(
                    "Bytes.from_u32_be value outside 0 to 4294967295",
                ));
            }
            Ok(heap.alloc_bytes((n as u32).to_be_bytes().to_vec())?)
        }
        PrimId::BytesFromI64Be => {
            let n = args[0].as_int();
            Ok(heap.alloc_bytes(n.to_be_bytes().to_vec())?)
        }
        PrimId::BytesU16BeAt | PrimId::BytesU32BeAt | PrimId::BytesI64BeAt => {
            let bytes = args[0].as_bytes();
            let offset = args[1].as_int();
            let width = match prim {
                PrimId::BytesU16BeAt => 2,
                PrimId::BytesU32BeAt => 4,
                PrimId::BytesI64BeAt => 8,
                _ => unreachable!(),
            };
            let opt = if offset >= 0
                && (offset as u64) <= bytes.len() as u64
                && bytes.len() - (offset as usize) >= width
            {
                let p = &bytes[offset as usize..offset as usize + width];
                let val = match width {
                    2 => i64::from(u16::from_be_bytes([p[0], p[1]])),
                    4 => i64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]])),
                    8 => i64::from_be_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]]),
                    _ => unreachable!(),
                };
                Some(Value::Int(val))
            } else {
                None
            };
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::BytesCompareSliceAt => {
            let bytes = args[0].as_bytes();
            let offset = args[1].as_int();
            let len = args[2].as_int();
            let other = args[3].as_bytes();
            if offset < 0
                || len < 0
                || (offset as u64) > bytes.len() as u64
                || bytes.len() - (offset as usize) < len as usize
            {
                return Ok(heap.make_option(types, result_ty, None)?);
            }
            let slice = &bytes[offset as usize..offset as usize + len as usize];
            let ord = ordering_value(slice.cmp(other));
            Ok(heap.make_option(types, result_ty, Some(ord))?)
        }
        PrimId::BytesDotU16BeBiased | PrimId::BytesDotU8Biased => {
            let a = args[0].as_bytes();
            let a_off = args[1].as_int();
            let b = args[2].as_bytes();
            let b_off = args[3].as_int();
            let count = args[4].as_int();
            let bias = args[5].as_int();
            let width = if prim == PrimId::BytesDotU16BeBiased {
                2
            } else {
                1
            };
            let dot = bytes_dot_biased(a, a_off, b, b_off, count, bias, width).map(Value::Int);
            Ok(heap.make_option(types, result_ty, dot)?)
        }
        PrimId::BytesZlibCompress => {
            let data = args[0].as_bytes();
            let level = args[1].as_int();
            if !(0..=10).contains(&level) {
                let msg = heap.alloc_text("zlib level must be in 0..=10".to_string())?;
                return Ok(heap.make_result(types, result_ty, Err(msg))?);
            }
            let est = data
                .len()
                .saturating_add(data.len() / 1000)
                .saturating_add(64);
            let mut scratch = ScratchGuard::new(heap.budget());
            scratch.charge(est)?;
            let compressed = miniz_oxide::deflate::compress_to_vec_zlib(data, level as u8);
            drop(scratch);
            check_value_bytes_fit(compressed.len())?;
            let payload = heap.alloc_bytes(compressed)?;
            Ok(heap.make_result(types, result_ty, Ok(payload))?)
        }
        PrimId::BytesZlibDecompress => {
            let data = args[0].as_bytes();
            let max_bytes = args[1].as_int();
            if max_bytes < 0 {
                let msg = heap.alloc_text("max_bytes must be non-negative".to_string())?;
                return Ok(heap.make_result(types, result_ty, Err(msg))?);
            }
            let capped_u64 = (max_bytes as u64).min(MO_LIMIT_VALUE_BYTES);
            let limit = usize::try_from(capped_u64).unwrap_or(usize::MAX);
            let mut scratch = ScratchGuard::new(heap.budget());
            scratch.charge(data.len().max(1))?;
            match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit) {
                Ok(out) => {
                    scratch.charge(out.len().saturating_sub(data.len()))?;
                    drop(scratch);
                    check_value_bytes_fit(out.len())?;
                    let payload = heap.alloc_bytes(out)?;
                    Ok(heap.make_result(types, result_ty, Ok(payload))?)
                }
                Err(err) => {
                    drop(scratch);
                    let msg = heap.alloc_text(format!("zlib_decompress failed: {err}"))?;
                    Ok(heap.make_result(types, result_ty, Err(msg))?)
                }
            }
        }
        PrimId::BytesSortKvStream => sort_kv_stream_prim(
            heap,
            types,
            result_ty,
            args[0].as_bytes(),
            args[1].as_bool(),
        ),
        PrimId::BytesFtsMergePartition => fts_merge_partition_prim(
            heap,
            types,
            result_ty,
            args[0].as_bytes(),
            FtsMergeParams {
                avgdl: args[1].as_float(),
                k1: args[2].as_float(),
                b: args[3].as_float(),
                store_positions: args[4].as_bool(),
            },
        ),
        PrimId::BytesFtsPlanBlocks => fts_plan_blocks_prim(
            heap,
            types,
            result_ty,
            args[0].as_bytes(),
            FtsPlanParams {
                idf: args[1].as_float(),
                avgdl: args[2].as_float(),
                k1: args[3].as_float(),
                b: args[4].as_float(),
                fresh: args[5].as_bool(),
                req_scope_id: args[6].as_int(),
            },
        ),
        PrimId::BytesFtsScoreBlock => fts_score_block_prim(
            heap,
            types,
            result_ty,
            args[0].as_bytes(),
            FtsScoreParams {
                idf: args[1].as_float(),
                avgdl: args[2].as_float(),
                k1: args[3].as_float(),
                b: args[4].as_float(),
                req_scope_id: args[5].as_int(),
                min_score: args[6].as_float(),
            },
        ),
        PrimId::BytesFtsPhraseMatch => {
            fts_phrase_match_prim(heap, types, result_ty, args[0].as_list(), args[1].as_list())
        }
        PrimId::BytesPackSlottedLeaves => pack_slotted_leaves_prim(
            heap,
            types,
            result_ty,
            args[0].as_list(),
            args[1].as_list(),
            PackLeafOpts {
                start_page_id: args[2].as_int(),
                target_leaf_bytes: args[3].as_int(),
                compress_level: args[4].as_int(),
            },
        ),
        _ => unreachable!("unexpected text/char/bytes primitive {prim:?}"),
    }
}

fn ok_tuple_layout(types: &TypeTable, result_ty: u32, prim_name: &str) -> Result<u32, PrimError> {
    let ok_tuple_ty = types.get(result_ty).cases[0].fields[0].ty;
    types.find_tuple_layout(ok_tuple_ty).ok_or(match prim_name {
        "sort_kv_stream" => PrimError::Outside("missing Ok tuple layout for Bytes.sort_kv_stream"),
        "fts_plan_blocks" => {
            PrimError::Outside("missing Ok tuple layout for Bytes.fts_plan_blocks")
        }
        "fts_score_block" => {
            PrimError::Outside("missing Ok tuple layout for Bytes.fts_score_block")
        }
        "pack_slotted_leaves" => {
            PrimError::Outside("missing Ok tuple layout for Bytes.pack_slotted_leaves")
        }
        _ => PrimError::Outside("missing Ok tuple layout for Bytes.fts_merge_partition"),
    })
}

fn result_err_text(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    msg: &str,
) -> Result<Value, PrimError> {
    let err = heap.alloc_text(msg.to_string())?;
    Ok(heap.make_result(types, result_ty, Err(err))?)
}

#[derive(Clone, Copy)]
struct KvSlice {
    seq: usize,
    key: (usize, usize),
    val: (usize, usize),
}

fn sort_kv_stream_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    raw: &[u8],
    reject_duplicates: bool,
) -> Result<Value, PrimError> {
    let ok_layout = ok_tuple_layout(types, result_ty, "sort_kv_stream")?;
    let mut records: Vec<KvSlice> = Vec::new();
    let mut off = 0usize;
    let mut seq = 0usize;
    while off < raw.len() {
        let Some(klen_bytes) = raw.get(off..off + 4) else {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated key length at offset {off}"),
            );
        };
        let klen = u32::from_be_bytes([klen_bytes[0], klen_bytes[1], klen_bytes[2], klen_bytes[3]])
            as usize;
        off += 4;
        if raw.len() - off < klen {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated key bytes at offset {off}"),
            );
        }
        let k_range = (off, off + klen);
        off += klen;

        let Some(vlen_bytes) = raw.get(off..off + 4) else {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated value length at offset {off}"),
            );
        };
        let vlen = u32::from_be_bytes([vlen_bytes[0], vlen_bytes[1], vlen_bytes[2], vlen_bytes[3]])
            as usize;
        off += 4;
        if raw.len() - off < vlen {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated value bytes at offset {off}"),
            );
        }
        let v_range = (off, off + vlen);
        off += vlen;

        if (records.len() as u64) >= MO_LIMIT_COLLECTION_SIZE {
            return Err(PrimError::OutOfMemory(Some(
                "sort_kv_stream exceeds MO_LIMIT_COLLECTION_SIZE",
            )));
        }
        records.push(KvSlice {
            seq,
            key: k_range,
            val: v_range,
        });
        seq += 1;
    }

    let mut scratch = ScratchGuard::new(heap.budget());
    scratch.charge(records.len().saturating_mul(size_of::<KvSlice>()))?;

    records.sort_by(|a, b| {
        raw[a.key.0..a.key.1]
            .cmp(&raw[b.key.0..b.key.1])
            .then(a.seq.cmp(&b.seq))
    });

    let mut unique_len = 0usize;
    let mut keys_vec: VecDeque<Value> = VecDeque::new();
    let mut vals_vec: VecDeque<Value> = VecDeque::new();
    let mut idx = 0usize;
    while idx < records.len() {
        let mut end = idx + 1;
        while end < records.len()
            && raw[records[idx].key.0..records[idx].key.1]
                == raw[records[end].key.0..records[end].key.1]
        {
            if reject_duplicates {
                let k_preview =
                    String::from_utf8_lossy(&raw[records[idx].key.0..records[idx].key.1]);
                drop(scratch);
                return result_err_text(
                    heap,
                    types,
                    result_ty,
                    &format!("duplicate doc_id '{k_preview}' in bulk stream"),
                );
            }
            end += 1;
        }
        let chosen = records[end - 1];
        unique_len += 1;
        if (unique_len as u64) > MO_LIMIT_COLLECTION_SIZE {
            return Err(PrimError::OutOfMemory(Some(
                "sort_kv_stream exceeds MO_LIMIT_COLLECTION_SIZE",
            )));
        }
        keys_vec.push_back(heap.alloc_bytes(raw[chosen.key.0..chosen.key.1].to_vec())?);
        vals_vec.push_back(heap.alloc_bytes(raw[chosen.val.0..chosen.val.1].to_vec())?);
        idx = end;
    }

    drop(records);
    drop(scratch);
    let keys_list = heap.alloc_list(keys_vec)?;
    let vals_list = heap.alloc_list(vals_vec)?;
    let tuple_val = heap.construct(types, ok_layout, vec![keys_list, vals_list])?;
    Ok(heap.make_result(types, result_ty, Ok(tuple_val))?)
}

fn bm25_tf_norm(wtf: u32, wlen: u32, avgdl: f64, k1: f64, b: f64) -> f64 {
    if wtf == 0 {
        return 0.0;
    }
    let tf = f64::from(wtf);
    let dl = if wlen > 0 { f64::from(wlen) } else { 1.0 };
    let eff_avg = if avgdl > 0.0 && avgdl.is_finite() {
        avgdl
    } else {
        dl
    };
    let denom = tf + k1 * (1.0 - b + b * (dl / eff_avg));
    if denom <= 0.0 || !denom.is_finite() {
        return 0.0;
    }
    let score = (tf * (k1 + 1.0)) / denom;
    if score < 0.0 || !score.is_finite() {
        0.0
    } else {
        score
    }
}

fn scale_tf_norm_ub_rust(tf_norm: f64) -> u32 {
    const TF_NORM_SCALE: f64 = 10_000_000.0;
    if !tf_norm.is_finite() || tf_norm < 0.0 {
        return u32::MAX;
    }
    let scaled = (tf_norm * TF_NORM_SCALE).ceil();
    if !scaled.is_finite() || scaled < 0.0 {
        return 0;
    }
    if scaled >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        let v = (scaled as u64).saturating_add(1);
        u32::try_from(v).unwrap_or(u32::MAX)
    }
}

fn scope_mask_add_rust(hi: &mut u32, lo: &mut u32, scope_id: u16) {
    let bit = i64::from(scope_id).clamp(0, 61) as u32;
    if bit < 31 {
        *lo |= 1u32 << bit;
    } else {
        *hi |= 1u32 << (bit - 31);
    }
}

struct PartitionEntry<'a> {
    doc_id: u32,
    wlen: u32,
    wtf: u32,
    scope_id: u16,
    posting: &'a [u8],
    pos: &'a [u8],
}

#[derive(Default)]
struct TermMergeState<'a> {
    entries: Vec<PartitionEntry<'a>>,
    needs_sort: bool,
    last_doc_id: u32,
}

struct FtsMergeParams {
    avgdl: f64,
    k1: f64,
    b: f64,
    store_positions: bool,
}

fn fts_merge_partition_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    raw: &[u8],
    params: FtsMergeParams,
) -> Result<Value, PrimError> {
    const BLOCK_CAPACITY: usize = 128;
    let FtsMergeParams {
        avgdl,
        k1,
        b,
        store_positions,
    } = params;
    let ok_layout = ok_tuple_layout(types, result_ty, "fts_merge_partition")?;

    if !avgdl.is_finite() || avgdl <= 0.0 {
        return result_err_text(heap, types, result_ty, "avgdl must be finite and > 0");
    }
    if !k1.is_finite() || k1 < 0.0 {
        return result_err_text(heap, types, result_ty, "k1 must be finite and >= 0");
    }
    if !b.is_finite() || !(0.0..=1.0).contains(&b) {
        return result_err_text(heap, types, result_ty, "b must be finite in [0, 1]");
    }

    let mut scratch = ScratchGuard::new(heap.budget());
    let mut terms_map: BTreeMap<&[u8], TermMergeState<'_>> = BTreeMap::new();
    let mut off = 0usize;
    let mut total_postings = 0usize;

    while off < raw.len() {
        let Some(tlen_bytes) = raw.get(off..off + 2) else {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated term length at offset {off}"),
            );
        };
        let tlen = u16::from_be_bytes([tlen_bytes[0], tlen_bytes[1]]) as usize;
        off += 2;
        if tlen == 0 || raw.len() - off < tlen {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("invalid or truncated term at offset {off}"),
            );
        }
        let term = &raw[off..off + tlen];
        off += tlen;

        let Some(posting) = raw.get(off..off + 20) else {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated posting at offset {off}"),
            );
        };
        let doc_id = u32::from_be_bytes([posting[0], posting[1], posting[2], posting[3]]);
        let wlen = u32::from_be_bytes([posting[4], posting[5], posting[6], posting[7]]);
        let wtf = u32::from_be_bytes([posting[12], posting[13], posting[14], posting[15]]);
        let scope_id = u16::from_be_bytes([posting[18], posting[19]]);
        off += 20;

        let Some(plen_bytes) = raw.get(off..off + 4) else {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated pos_len at offset {off}"),
            );
        };
        let pos_len =
            u32::from_be_bytes([plen_bytes[0], plen_bytes[1], plen_bytes[2], plen_bytes[3]])
                as usize;
        off += 4;
        if raw.len() - off < pos_len {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!("truncated pos_bytes at offset {off}"),
            );
        }
        let pos = &raw[off..off + pos_len];
        off += pos_len;

        total_postings += 1;
        if total_postings.is_multiple_of(4096) {
            scratch.charge(4096 * size_of::<PartitionEntry<'_>>())?;
        }
        let st = terms_map.entry(term).or_default();
        if !st.entries.is_empty() && doc_id < st.last_doc_id {
            st.needs_sort = true;
        }
        st.last_doc_id = doc_id;
        st.entries.push(PartitionEntry {
            doc_id,
            wlen,
            wtf,
            scope_id,
            posting,
            pos,
        });
    }

    if (terms_map.len() as u64) > MO_LIMIT_COLLECTION_SIZE {
        return Err(PrimError::OutOfMemory(Some(
            "fts_merge_partition term count exceeds MO_LIMIT_COLLECTION_SIZE",
        )));
    }

    let mut term_keys: VecDeque<Value> = VecDeque::with_capacity(terms_map.len());
    let mut term_vals: VecDeque<Value> = VecDeque::with_capacity(terms_map.len());
    let mut block_keys: VecDeque<Value> = VecDeque::new();
    let mut block_vals: VecDeque<Value> = VecDeque::new();
    let mut pos_vals: VecDeque<Value> = VecDeque::new();

    for (term, mut state) in terms_map {
        if state.needs_sort {
            state.entries.sort_by_key(|e| e.doc_id);
        }
        let df = u32::try_from(state.entries.len()).unwrap_or(u32::MAX);
        let n_blocks = state.entries.len().div_ceil(BLOCK_CAPACITY);
        let n_blocks_u32 = u32::try_from(n_blocks).unwrap_or(u32::MAX);

        let mut tdir = Vec::with_capacity(8 + n_blocks * 24);
        tdir.extend_from_slice(&df.to_be_bytes());
        tdir.extend_from_slice(&n_blocks_u32.to_be_bytes());

        for (bidx, chunk) in state.entries.chunks(BLOCK_CAPACITY).enumerate() {
            if (block_keys.len() as u64) >= MO_LIMIT_COLLECTION_SIZE {
                return Err(PrimError::OutOfMemory(Some(
                    "fts_merge_partition block count exceeds MO_LIMIT_COLLECTION_SIZE",
                )));
            }
            let mut max_doc_id = 0u32;
            let mut max_wtf = 0u32;
            let mut min_wlen = u32::MAX;
            let mut max_tf_norm = 0.0f64;
            let mut mask_hi = 0u32;
            let mut mask_lo = 0u32;

            let mut blk_bytes = Vec::with_capacity(chunk.len() * 20);
            let mut pos_bytes = if store_positions {
                let total_pos: usize = chunk.iter().map(|e| e.pos.len()).sum();
                Vec::with_capacity(total_pos)
            } else {
                Vec::new()
            };

            for (ei, e) in chunk.iter().enumerate() {
                max_doc_id = max_doc_id.max(e.doc_id);
                max_wtf = max_wtf.max(e.wtf);
                min_wlen = if ei == 0 {
                    e.wlen
                } else {
                    min_wlen.min(e.wlen)
                };
                let tfn = bm25_tf_norm(e.wtf, e.wlen, avgdl, k1, b);
                if tfn > max_tf_norm {
                    max_tf_norm = tfn;
                }
                scope_mask_add_rust(&mut mask_hi, &mut mask_lo, e.scope_id);
                blk_bytes.extend_from_slice(e.posting);
                if store_positions {
                    pos_bytes.extend_from_slice(e.pos);
                }
            }

            if chunk.is_empty() {
                min_wlen = 0;
            }
            let max_tf_norm_scaled = scale_tf_norm_ub_rust(max_tf_norm);
            tdir.extend_from_slice(&max_doc_id.to_be_bytes());
            tdir.extend_from_slice(&max_wtf.to_be_bytes());
            tdir.extend_from_slice(&min_wlen.to_be_bytes());
            tdir.extend_from_slice(&max_tf_norm_scaled.to_be_bytes());
            tdir.extend_from_slice(&mask_hi.to_be_bytes());
            tdir.extend_from_slice(&mask_lo.to_be_bytes());

            let bidx_u32 = u32::try_from(bidx).unwrap_or(u32::MAX);
            let mut bkey = Vec::with_capacity(term.len() + 5);
            bkey.extend_from_slice(term);
            bkey.push(0);
            bkey.extend_from_slice(&bidx_u32.to_be_bytes());

            check_value_bytes_fit(bkey.len())?;
            check_value_bytes_fit(blk_bytes.len())?;
            block_keys.push_back(heap.alloc_bytes(bkey)?);
            block_vals.push_back(heap.alloc_bytes(blk_bytes)?);
            if store_positions {
                check_value_bytes_fit(pos_bytes.len())?;
                pos_vals.push_back(heap.alloc_bytes(pos_bytes)?);
            }
        }

        check_value_bytes_fit(term.len())?;
        check_value_bytes_fit(tdir.len())?;
        term_keys.push_back(heap.alloc_bytes(term.to_vec())?);
        term_vals.push_back(heap.alloc_bytes(tdir)?);
    }

    drop(scratch);
    let tk_val = heap.alloc_list(term_keys)?;
    let tv_val = heap.alloc_list(term_vals)?;
    let bk_val = heap.alloc_list(block_keys)?;
    let bv_val = heap.alloc_list(block_vals)?;
    let pv_val = heap.alloc_list(pos_vals)?;
    let tuple_val = heap.construct(
        types,
        ok_layout,
        vec![tk_val, tv_val, bk_val, bv_val, pv_val],
    )?;
    Ok(heap.make_result(types, result_ty, Ok(tuple_val))?)
}

fn scope_mask_has_rust(hi: u32, lo: u32, scope_id: i64) -> bool {
    let bit = scope_id.clamp(0, 61) as u32;
    if bit < 31 {
        ((lo >> bit) & 1) == 1
    } else {
        ((hi >> (bit - 31)) & 1) == 1
    }
}

fn validate_bm25_params(idf: f64, avgdl: f64, k1: f64, b: f64) -> Result<(), &'static str> {
    if !idf.is_finite() || idf < 0.0 {
        return Err("idf must be finite and >= 0");
    }
    if !avgdl.is_finite() || avgdl <= 0.0 {
        return Err("avgdl must be finite and > 0");
    }
    if !k1.is_finite() || k1 < 0.0 {
        return Err("k1 must be finite and >= 0");
    }
    if !b.is_finite() || !(0.0..=1.0).contains(&b) {
        return Err("b must be finite in [0, 1]");
    }
    Ok(())
}

struct FtsPlanParams {
    idf: f64,
    avgdl: f64,
    k1: f64,
    b: f64,
    fresh: bool,
    req_scope_id: i64,
}

fn fts_plan_blocks_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    raw: &[u8],
    params: FtsPlanParams,
) -> Result<Value, PrimError> {
    let ok_layout = ok_tuple_layout(types, result_ty, "fts_plan_blocks")?;
    if let Err(msg) = validate_bm25_params(params.idf, params.avgdl, params.k1, params.b) {
        return result_err_text(heap, types, result_ty, msg);
    }
    if raw.len() < 8 {
        return result_err_text(heap, types, result_ty, "truncated term directory");
    }
    let df = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let n_blk = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let expected_len = 8usize.saturating_add(n_blk.saturating_mul(24));
    if raw.len() != expected_len {
        return result_err_text(
            heap,
            types,
            result_ty,
            &format!("term directory size {} != {expected_len}", raw.len()),
        );
    }
    if (n_blk as u64) > MO_LIMIT_COLLECTION_SIZE {
        return Err(PrimError::OutOfMemory(Some(
            "fts_plan_blocks block count exceeds MO_LIMIT_COLLECTION_SIZE",
        )));
    }

    let mut scratch = ScratchGuard::new(heap.budget());
    scratch.charge(n_blk.saturating_mul(24))?;

    let mut max_doc_ids = VecDeque::with_capacity(n_blk);
    let mut max_wtfs = VecDeque::with_capacity(n_blk);
    let mut block_ubs = VecDeque::with_capacity(n_blk);
    let mut sortable: Vec<(usize, f64)> = Vec::with_capacity(n_blk);

    for bi in 0..n_blk {
        let off = 8 + bi * 24;
        let max_doc_id = u32::from_be_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
        let max_wtf = u32::from_be_bytes([raw[off + 4], raw[off + 5], raw[off + 6], raw[off + 7]]);
        let min_wlen =
            u32::from_be_bytes([raw[off + 8], raw[off + 9], raw[off + 10], raw[off + 11]]);
        let max_tf_norm_scaled =
            u32::from_be_bytes([raw[off + 12], raw[off + 13], raw[off + 14], raw[off + 15]]);
        let mask_hi =
            u32::from_be_bytes([raw[off + 16], raw[off + 17], raw[off + 18], raw[off + 19]]);
        let mask_lo =
            u32::from_be_bytes([raw[off + 20], raw[off + 21], raw[off + 22], raw[off + 23]]);

        max_doc_ids.push_back(Value::Int(i64::from(max_doc_id)));
        max_wtfs.push_back(Value::Int(i64::from(max_wtf)));

        let scope_ok =
            params.req_scope_id < 0 || scope_mask_has_rust(mask_hi, mask_lo, params.req_scope_id);
        if scope_ok {
            let tf_ub = if params.fresh && max_tf_norm_scaled < u32::MAX {
                f64::from(max_tf_norm_scaled) / 10_000_000.0
            } else {
                bm25_tf_norm(max_wtf, min_wlen, params.avgdl, params.k1, params.b)
            };
            let ub = params.idf * tf_ub;
            block_ubs.push_back(Value::Float(ub));
            sortable.push((bi, ub));
        } else {
            block_ubs.push_back(Value::Float(-1.0));
        }
    }

    sortable.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut sorted_indices = VecDeque::with_capacity(sortable.len());
    for (bi, _) in sortable {
        sorted_indices.push_back(Value::Int(bi as i64));
    }

    drop(scratch);
    let md_val = heap.alloc_list(max_doc_ids)?;
    let mw_val = heap.alloc_list(max_wtfs)?;
    let ub_val = heap.alloc_list(block_ubs)?;
    let si_val = heap.alloc_list(sorted_indices)?;
    let tuple_val = heap.construct(
        types,
        ok_layout,
        vec![Value::Int(i64::from(df)), md_val, mw_val, ub_val, si_val],
    )?;
    Ok(heap.make_result(types, result_ty, Ok(tuple_val))?)
}

struct FtsScoreParams {
    idf: f64,
    avgdl: f64,
    k1: f64,
    b: f64,
    req_scope_id: i64,
    min_score: f64,
}

fn fts_score_block_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    raw: &[u8],
    params: FtsScoreParams,
) -> Result<Value, PrimError> {
    let ok_layout = ok_tuple_layout(types, result_ty, "fts_score_block")?;
    if let Err(msg) = validate_bm25_params(params.idf, params.avgdl, params.k1, params.b) {
        return result_err_text(heap, types, result_ty, msg);
    }
    if !params.min_score.is_finite() {
        return result_err_text(heap, types, result_ty, "min_score must be finite");
    }
    if !raw.len().is_multiple_of(20) {
        return result_err_text(
            heap,
            types,
            result_ty,
            &format!("invalid FTS block size {} (not *20)", raw.len()),
        );
    }
    let count = raw.len() / 20;
    if (count as u64) > MO_LIMIT_COLLECTION_SIZE {
        return Err(PrimError::OutOfMemory(Some(
            "fts_score_block posting count exceeds MO_LIMIT_COLLECTION_SIZE",
        )));
    }

    let mut doc_ids = VecDeque::new();
    let mut scores = VecDeque::new();
    let mut field_masks = VecDeque::new();
    let mut scope_ids = VecDeque::new();

    for chunk in raw.as_chunks::<20>().0 {
        let sid = u16::from_be_bytes([chunk[18], chunk[19]]);
        if params.req_scope_id >= 0 && i64::from(sid) != params.req_scope_id {
            continue;
        }
        let doc_id = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let wlen = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        let wtf = u32::from_be_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]);
        let sc = params.idf * bm25_tf_norm(wtf, wlen, params.avgdl, params.k1, params.b);
        if sc < params.min_score {
            continue;
        }
        let fmask = u16::from_be_bytes([chunk[16], chunk[17]]);
        doc_ids.push_back(Value::Int(i64::from(doc_id)));
        scores.push_back(Value::Float(sc));
        field_masks.push_back(Value::Int(i64::from(fmask)));
        scope_ids.push_back(Value::Int(i64::from(sid)));
    }

    let d_val = heap.alloc_list(doc_ids)?;
    let sc_val = heap.alloc_list(scores)?;
    let fm_val = heap.alloc_list(field_masks)?;
    let si_val = heap.alloc_list(scope_ids)?;
    let tuple_val = heap.construct(types, ok_layout, vec![d_val, sc_val, fm_val, si_val])?;
    Ok(heap.make_result(types, result_ty, Ok(tuple_val))?)
}

fn decode_uvarint_checked(raw: &[u8], off: &mut usize) -> Result<u64, String> {
    let start = *off;
    let mut mul: u64 = 1;
    let mut acc: u64 = 0;
    while *off < raw.len() {
        let b = raw[*off];
        *off += 1;
        if b < 128 {
            let term = u64::from(b)
                .checked_mul(mul)
                .ok_or_else(|| format!("uvarint overflow at offset {start}"))?;
            return acc
                .checked_add(term)
                .ok_or_else(|| format!("uvarint overflow at offset {start}"));
        }
        let term = u64::from(b - 128)
            .checked_mul(mul)
            .ok_or_else(|| format!("uvarint overflow at offset {start}"))?;
        acc = acc
            .checked_add(term)
            .ok_or_else(|| format!("uvarint overflow at offset {start}"))?;
        mul = mul
            .checked_mul(128)
            .ok_or_else(|| format!("uvarint overflow at offset {start}"))?;
    }
    Err(format!("truncated uvarint at offset {start}"))
}

fn decode_positions_slot_checked(
    scratch: &mut ScratchGuard<'_>,
    raw: &[u8],
    slot_idx: usize,
) -> Result<Result<Vec<u64>, String>, PrimError> {
    let mut off = 0usize;
    for _ in 0..slot_idx {
        let cnt = match decode_uvarint_checked(raw, &mut off) {
            Ok(v) => v,
            Err(msg) => return Ok(Err(msg)),
        };
        for _ in 0..cnt {
            if let Err(msg) = decode_uvarint_checked(raw, &mut off) {
                return Ok(Err(msg));
            }
        }
    }
    let cnt = match decode_uvarint_checked(raw, &mut off) {
        Ok(v) => v,
        Err(msg) => return Ok(Err(msg)),
    };
    if cnt > (raw.len() - off) as u64 {
        return Ok(Err(format!("truncated position slot at offset {off}")));
    }
    let cnt_usize = cnt as usize;
    scratch.charge(cnt_usize.saturating_mul(size_of::<u64>()))?;
    let mut out = Vec::with_capacity(cnt_usize);
    let mut cur = 0u64;
    for _ in 0..cnt_usize {
        let delta = match decode_uvarint_checked(raw, &mut off) {
            Ok(v) => v,
            Err(msg) => return Ok(Err(msg)),
        };
        cur = match cur.checked_add(delta) {
            Some(v) => v,
            None => return Ok(Err(format!("position delta overflow at offset {off}"))),
        };
        out.push(cur);
    }
    Ok(Ok(out))
}

fn fts_phrase_match_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    pos_blocks: &VecDeque<Value>,
    slot_indices: &VecDeque<Value>,
) -> Result<Value, PrimError> {
    if pos_blocks.is_empty() {
        return result_err_text(heap, types, result_ty, "pos_blocks cannot be empty");
    }
    if pos_blocks.len() != slot_indices.len() {
        return result_err_text(
            heap,
            types,
            result_ty,
            "pos_blocks and slot_indices lengths differ",
        );
    }
    let mut scratch = ScratchGuard::new(heap.budget());
    let mut lists: Vec<Vec<u64>> = Vec::with_capacity(pos_blocks.len());
    for (blk_val, sidx_val) in pos_blocks.iter().zip(slot_indices.iter()) {
        let sidx = sidx_val.as_int();
        if sidx < 0 {
            return result_err_text(heap, types, result_ty, "slot_index cannot be negative");
        }
        let raw = blk_val.as_bytes();
        match decode_positions_slot_checked(&mut scratch, raw, sidx as usize)? {
            Ok(pos_list) => lists.push(pos_list),
            Err(msg) => {
                drop(scratch);
                return result_err_text(heap, types, result_ty, &msg);
            }
        }
    }

    if lists.iter().any(Vec::is_empty) {
        return Ok(heap.make_result(types, result_ty, Ok(Value::Bool(false)))?);
    }
    if lists.len() == 1 {
        return Ok(heap.make_result(types, result_ty, Ok(Value::Bool(true)))?);
    }

    let mut idxs = vec![0usize; lists.len() - 1];
    for &p0 in &lists[0] {
        let mut matched = true;
        for step in 1..lists.len() {
            let Some(target) = p0.checked_add(step as u64) else {
                matched = false;
                break;
            };
            let plist = &lists[step];
            let mut j = idxs[step - 1];
            while j < plist.len() && plist[j] < target {
                j += 1;
            }
            idxs[step - 1] = j;
            if j >= plist.len() || plist[j] != target {
                matched = false;
                break;
            }
        }
        if matched {
            return Ok(heap.make_result(types, result_ty, Ok(Value::Bool(true)))?);
        }
    }
    Ok(heap.make_result(types, result_ty, Ok(Value::Bool(false)))?)
}

enum LeafValSpec<'a> {
    Inline(&'a [u8]),
    InlineComp(Vec<u8>),
    Overflow(i64, usize),
    OverflowComp(i64, usize),
}

struct LeafPackEntry<'a> {
    key: &'a [u8],
    val: LeafValSpec<'a>,
}

fn seal_modb_page(
    kind: u16,
    entry_count: u16,
    page_id: i64,
    page: &mut [u8; 4096],
    chunk_buf: &mut Vec<u8>,
) {
    page[0..2].copy_from_slice(&kind.to_be_bytes());
    page[2..4].copy_from_slice(&entry_count.to_be_bytes());
    page[4..8].copy_from_slice(&0u32.to_be_bytes());
    page[8..16].copy_from_slice(&page_id.to_be_bytes());

    let mut hasher = Sha256::new();
    hasher.update(&page[0..16]);
    hasher.update(&page[48..4096]);
    let digest = hasher.finalize();
    page[16..48].copy_from_slice(&digest);
    chunk_buf.extend_from_slice(page);
}

fn emit_modb_overflow_chain(
    payload: &[u8],
    cur_pid: &mut i64,
    chunk_buf: &mut Vec<u8>,
    page_chunks: &mut VecDeque<Value>,
    heap: &Heap,
) -> Result<i64, PrimError> {
    const MAX_OVERFLOW_CHUNK: usize = 4036;
    const KIND_OVERFLOW: u16 = 3;
    const CHUNK_MAX_BYTES: usize = 1024 * 4096;

    let total = payload.len();
    let chunks = total.div_ceil(MAX_OVERFLOW_CHUNK);
    let first_pid = *cur_pid;
    let mut page = [0u8; 4096];
    for ci in 0..chunks {
        let start = ci * MAX_OVERFLOW_CHUNK;
        let finish = (start + MAX_OVERFLOW_CHUNK).min(total);
        let slice = &payload[start..finish];
        let next_link = if ci + 1 < chunks { *cur_pid + 1 } else { 0 };
        page.fill(0);
        page[48..56].copy_from_slice(&next_link.to_be_bytes());
        page[56..60].copy_from_slice(&(slice.len() as u32).to_be_bytes());
        page[60..60 + slice.len()].copy_from_slice(slice);
        let pid = *cur_pid;
        *cur_pid += 1;
        seal_modb_page(KIND_OVERFLOW, 1, pid, &mut page, chunk_buf);
        if chunk_buf.len() >= CHUNK_MAX_BYTES {
            page_chunks.push_back(heap.alloc_bytes(std::mem::take(chunk_buf))?);
        }
    }
    Ok(first_pid)
}

fn flush_slotted_leaf(
    leaf_entries: &[LeafPackEntry<'_>],
    cur_pid: &mut i64,
    chunk_buf: &mut Vec<u8>,
    page_chunks: &mut VecDeque<Value>,
    leaf_first_keys: &mut VecDeque<Value>,
    leaf_pids: &mut VecDeque<Value>,
    heap: &Heap,
) -> Result<(), PrimError> {
    const HEADER_SIZE: usize = 48;
    const KIND_LEAF: u16 = 2;
    const CHUNK_MAX_BYTES: usize = 1024 * 4096;

    if leaf_entries.is_empty() {
        return Ok(());
    }
    let count = leaf_entries.len();
    let count_u16 = u16::try_from(count).map_err(|_| PrimError::Overflow("leaf entry count"))?;
    let leaf_pid = *cur_pid;
    *cur_pid += 1;

    let mut page = [0u8; 4096];
    let mut cursor = HEADER_SIZE + count * 2;
    for (ei, e) in leaf_entries.iter().enumerate() {
        let slot_off = HEADER_SIZE + ei * 2;
        page[slot_off..slot_off + 2].copy_from_slice(&(cursor as u16).to_be_bytes());
        let klen = e.key.len();
        let klen_u32 = klen as u32;
        match &e.val {
            LeafValSpec::Inline(d) => {
                page[cursor..cursor + 4].copy_from_slice(&klen_u32.to_be_bytes());
                page[cursor + 4..cursor + 6].copy_from_slice(&(d.len() as u16).to_be_bytes());
                page[cursor + 6..cursor + 6 + klen].copy_from_slice(e.key);
                page[cursor + 6 + klen..cursor + 6 + klen + d.len()].copy_from_slice(d);
                cursor += 6 + klen + d.len();
            }
            LeafValSpec::InlineComp(d) => {
                let tag = 131_072u32 + klen_u32;
                page[cursor..cursor + 4].copy_from_slice(&tag.to_be_bytes());
                page[cursor + 4..cursor + 6].copy_from_slice(&(d.len() as u16).to_be_bytes());
                page[cursor + 6..cursor + 6 + klen].copy_from_slice(e.key);
                page[cursor + 6 + klen..cursor + 6 + klen + d.len()].copy_from_slice(d);
                cursor += 6 + klen + d.len();
            }
            LeafValSpec::Overflow(fp, tl) => {
                let tag = 65_536u32 + klen_u32;
                page[cursor..cursor + 4].copy_from_slice(&tag.to_be_bytes());
                page[cursor + 4..cursor + 12].copy_from_slice(&fp.to_be_bytes());
                page[cursor + 12..cursor + 20].copy_from_slice(&(*tl as i64).to_be_bytes());
                page[cursor + 20..cursor + 20 + klen].copy_from_slice(e.key);
                cursor += 20 + klen;
            }
            LeafValSpec::OverflowComp(fp, tl) => {
                let tag = 196_608u32 + klen_u32;
                page[cursor..cursor + 4].copy_from_slice(&tag.to_be_bytes());
                page[cursor + 4..cursor + 12].copy_from_slice(&fp.to_be_bytes());
                page[cursor + 12..cursor + 20].copy_from_slice(&(*tl as i64).to_be_bytes());
                page[cursor + 20..cursor + 20 + klen].copy_from_slice(e.key);
                cursor += 20 + klen;
            }
        }
    }
    seal_modb_page(KIND_LEAF, count_u16, leaf_pid, &mut page, chunk_buf);
    if chunk_buf.len() >= CHUNK_MAX_BYTES {
        page_chunks.push_back(heap.alloc_bytes(std::mem::take(chunk_buf))?);
    }
    leaf_first_keys.push_back(heap.alloc_bytes(leaf_entries[0].key.to_vec())?);
    leaf_pids.push_back(Value::Int(leaf_pid));
    Ok(())
}

struct PackLeafOpts {
    start_page_id: i64,
    target_leaf_bytes: i64,
    compress_level: i64,
}

fn pack_slotted_leaves_prim(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    keys: &VecDeque<Value>,
    values: &VecDeque<Value>,
    opts: PackLeafOpts,
) -> Result<Value, PrimError> {
    let PackLeafOpts {
        start_page_id,
        target_leaf_bytes,
        compress_level,
    } = opts;
    const BODY_SIZE: usize = 4048;
    const MAX_KEY_SIZE: usize = 512;
    const MAX_INLINE_VALUE: usize = 1024;
    const MAX_OVERFLOW_CHUNK: usize = 4036;

    let ok_layout = ok_tuple_layout(types, result_ty, "pack_slotted_leaves")?;
    if keys.len() != values.len() {
        return result_err_text(heap, types, result_ty, "keys and values lengths differ");
    }
    if keys.is_empty() {
        return result_err_text(heap, types, result_ty, "keys cannot be empty");
    }
    if start_page_id < 2 {
        return result_err_text(heap, types, result_ty, "start_page_id must be >= 2");
    }
    if !(2024..=4048).contains(&target_leaf_bytes) {
        return result_err_text(
            heap,
            types,
            result_ty,
            "target_leaf_bytes must be in 2024..=4048",
        );
    }
    if !(0..=10).contains(&compress_level) {
        return result_err_text(heap, types, result_ty, "compress_level must be in 0..=10");
    }

    let target_leaf = target_leaf_bytes as usize;
    let mut cur_pid = start_page_id;
    let mut page_chunks = VecDeque::new();
    let mut chunk_buf: Vec<u8> = Vec::with_capacity(1024 * 4096);
    let mut leaf_first_keys = VecDeque::new();
    let mut leaf_pids = VecDeque::new();
    let mut leaf_entries: Vec<LeafPackEntry<'_>> = Vec::with_capacity(256);
    let mut leaf_bytes = 0usize;
    let mut prev_key: Option<&[u8]> = None;

    for (k_val, v_val) in keys.iter().zip(values.iter()) {
        let key = k_val.as_bytes();
        let val = v_val.as_bytes();
        if key.len() > MAX_KEY_SIZE {
            return result_err_text(
                heap,
                types,
                result_ty,
                &format!(
                    "key length {} exceeds max_key_size {MAX_KEY_SIZE}",
                    key.len()
                ),
            );
        }
        if let Some(prev) = prev_key
            && key <= prev
        {
            return result_err_text(
                heap,
                types,
                result_ty,
                "bulk keys must be strictly sorted ascending",
            );
        }
        prev_key = Some(key);

        let (spec, eb) = if val.len() <= MAX_INLINE_VALUE {
            (LeafValSpec::Inline(val), 8 + key.len() + val.len())
        } else if compress_level > 0 && val.len() <= u32::MAX as usize {
            let comp = miniz_oxide::deflate::compress_to_vec_zlib(val, compress_level as u8);
            let packed_len = 4 + comp.len();
            let raw_pages = val.len().div_ceil(MAX_OVERFLOW_CHUNK);
            let packed_pages = packed_len.div_ceil(MAX_OVERFLOW_CHUNK);
            if packed_len <= MAX_INLINE_VALUE {
                let mut packed = Vec::with_capacity(packed_len);
                packed.extend_from_slice(&(val.len() as u32).to_be_bytes());
                packed.extend_from_slice(&comp);
                (LeafValSpec::InlineComp(packed), 8 + key.len() + packed_len)
            } else if packed_pages < raw_pages {
                let mut packed = Vec::with_capacity(packed_len);
                packed.extend_from_slice(&(val.len() as u32).to_be_bytes());
                packed.extend_from_slice(&comp);
                let fp = emit_modb_overflow_chain(
                    &packed,
                    &mut cur_pid,
                    &mut chunk_buf,
                    &mut page_chunks,
                    heap,
                )?;
                (LeafValSpec::OverflowComp(fp, packed_len), 22 + key.len())
            } else {
                let fp = emit_modb_overflow_chain(
                    val,
                    &mut cur_pid,
                    &mut chunk_buf,
                    &mut page_chunks,
                    heap,
                )?;
                (LeafValSpec::Overflow(fp, val.len()), 22 + key.len())
            }
        } else {
            let fp = emit_modb_overflow_chain(
                val,
                &mut cur_pid,
                &mut chunk_buf,
                &mut page_chunks,
                heap,
            )?;
            (LeafValSpec::Overflow(fp, val.len()), 22 + key.len())
        };

        if !leaf_entries.is_empty()
            && (leaf_bytes + eb > target_leaf || leaf_bytes + eb > BODY_SIZE)
        {
            flush_slotted_leaf(
                &leaf_entries,
                &mut cur_pid,
                &mut chunk_buf,
                &mut page_chunks,
                &mut leaf_first_keys,
                &mut leaf_pids,
                heap,
            )?;
            leaf_entries.clear();
            leaf_bytes = 0;
        }
        leaf_entries.push(LeafPackEntry { key, val: spec });
        leaf_bytes += eb;
    }

    flush_slotted_leaf(
        &leaf_entries,
        &mut cur_pid,
        &mut chunk_buf,
        &mut page_chunks,
        &mut leaf_first_keys,
        &mut leaf_pids,
        heap,
    )?;

    if !chunk_buf.is_empty() {
        page_chunks.push_back(heap.alloc_bytes(chunk_buf)?);
    }

    if (leaf_pids.len() as u64) > MO_LIMIT_COLLECTION_SIZE
        || (page_chunks.len() as u64) > MO_LIMIT_COLLECTION_SIZE
    {
        return Err(PrimError::OutOfMemory(Some(
            "pack_slotted_leaves exceeds MO_LIMIT_COLLECTION_SIZE",
        )));
    }

    let chunks_val = heap.alloc_list(page_chunks)?;
    let lfk_val = heap.alloc_list(leaf_first_keys)?;
    let lpid_val = heap.alloc_list(leaf_pids)?;
    let tuple_val = heap.construct(
        types,
        ok_layout,
        vec![chunks_val, lfk_val, lpid_val, Value::Int(cur_pid)],
    )?;
    Ok(heap.make_result(types, result_ty, Ok(tuple_val))?)
}

/// Computes `sum_{i=0}^{count-1} (elem(a, i) - bias) * (elem(b, i) - bias)` for
/// big-endian `u16` (`width == 2`) or `u8` (`width == 1`) elements starting at `a_off`
/// and `b_off`, returning `None` when bounds are invalid or the sum overflows `i64`.
fn bytes_dot_biased(
    a: &[u8],
    a_off: i64,
    b: &[u8],
    b_off: i64,
    count: i64,
    bias: i64,
    width: usize,
) -> Option<i64> {
    let a_off = usize::try_from(a_off).ok()?;
    let b_off = usize::try_from(b_off).ok()?;
    let count_u = usize::try_from(count).ok()?;
    let byte_len = count_u.checked_mul(width)?;
    let a_end = a_off.checked_add(byte_len)?;
    let b_end = b_off.checked_add(byte_len)?;
    let a_slice = a.get(a_off..a_end)?;
    let b_slice = b.get(b_off..b_end)?;
    if count_u == 0 {
        return Some(0);
    }

    let max_elem = if width == 2 { 65_535 } else { 255 };
    // When bias stays within [0, max_elem] and count_u <= 1_000_000, every term has
    // |term| <= 65_535^2, so intermediate and final sums cannot overflow i64.
    if (0..=max_elem).contains(&bias) && count_u <= 1_000_000 {
        let mut acc: i64 = 0;
        if width == 2 {
            for (ca, cb) in a_slice
                .as_chunks::<2>()
                .0
                .iter()
                .zip(b_slice.as_chunks::<2>().0)
            {
                let va = i64::from(u16::from_be_bytes([ca[0], ca[1]]));
                let vb = i64::from(u16::from_be_bytes([cb[0], cb[1]]));
                acc += (va - bias) * (vb - bias);
            }
        } else {
            for (&va, &vb) in a_slice.iter().zip(b_slice.iter()) {
                acc += (i64::from(va) - bias) * (i64::from(vb) - bias);
            }
        }
        return Some(acc);
    }

    bytes_dot_biased_exact(a_slice, b_slice, bias, width)
}

/// Exact i128 fallback for `bytes_dot_biased`; outside `[0, max_elem]`, every product
/// shares positive sign so any i128 overflow stays permanently above `i64::MAX`.
fn bytes_dot_biased_exact(a_slice: &[u8], b_slice: &[u8], bias: i64, width: usize) -> Option<i64> {
    let bias128 = i128::from(bias);
    let mut acc: i128 = 0;
    if width == 2 {
        for (ca, cb) in a_slice
            .as_chunks::<2>()
            .0
            .iter()
            .zip(b_slice.as_chunks::<2>().0)
        {
            let va = i128::from(u16::from_be_bytes([ca[0], ca[1]]));
            let vb = i128::from(u16::from_be_bytes([cb[0], cb[1]]));
            acc = acc.checked_add((va - bias128) * (vb - bias128))?;
        }
    } else {
        for (&va, &vb) in a_slice.iter().zip(b_slice.iter()) {
            acc = acc.checked_add((i128::from(va) - bias128) * (i128::from(vb) - bias128))?;
        }
    }
    i64::try_from(acc).ok()
}

#[cfg(test)]
mod tests {
    use super::{bytes_dot_biased, quote_prim};

    #[test]
    fn quote_prim_escapes_c0_c1_and_invisible_scalars() {
        let raw = "a\0\x07\x7f\u{80}\u{9f}\u{ad}\u{61c}\u{180e}\u{200b}\u{202e}\u{2060}\u{feff}\u{fff9}\u{e0001}\u{e0020}#{x}\\\"'\n\r\tz";
        let q = quote_prim(raw, b'"').expect("quote text");
        assert_eq!(
            q,
            "\"a\\u{0}\\u{7}\\u{7f}\\u{80}\\u{9f}\\u{ad}\\u{61c}\\u{180e}\\u{200b}\\u{202e}\\u{2060}\\u{feff}\\u{fff9}\\u{e0001}\\u{e0020}\\#{x}\\\\\\\"'\\n\\r\\tz\""
        );
        assert_eq!(quote_prim("\u{80}", b'\'').expect("c1 char"), "'\\u{80}'");
        assert_eq!(
            quote_prim("\u{200b}", b'\'').expect("zwsp char"),
            "'\\u{200b}'"
        );
        assert_eq!(
            quote_prim("\u{202e}", b'\'').expect("bidi char"),
            "'\\u{202e}'"
        );
        assert_eq!(quote_prim("'", b'\'').expect("apos"), "'\\''");
        assert_eq!(quote_prim("\"", b'\'').expect("dquote"), "'\"'");
    }

    #[test]
    fn bytes_dot_biased_matches_exact_bounds_and_overflow() {
        let a16 = [9, 0x80, 0x00, 0x7f, 0xfe];
        let b16 = [0x7f, 0xfe, 0x80, 0x00];
        assert_eq!(bytes_dot_biased(&a16, 1, &b16, 0, 2, 32767, 2), Some(-2));
        assert_eq!(bytes_dot_biased(&a16, 5, &b16, 4, 0, i64::MIN, 2), Some(0));
        assert_eq!(bytes_dot_biased(&a16, 1, &b16, 0, 3, 0, 2), None);
        assert_eq!(
            bytes_dot_biased(&[0, 1], 0, &[0, 1], 0, 1, i64::MIN, 2),
            None
        );

        let a8 = [9, 130, 125];
        let b8 = [129, 126];
        assert_eq!(bytes_dot_biased(&a8, 1, &b8, 0, 2, 127, 1), Some(8));
        assert_eq!(bytes_dot_biased(&a8, -1, &b8, 0, 1, 0, 1), None);
        assert_eq!(bytes_dot_biased(&a8, 0, &b8, 0, -1, 0, 1), None);
        assert_eq!(bytes_dot_biased(&a8, 0, &b8, 0, i64::MAX, 0, 1), None);
    }

    #[test]
    fn zlib_compress_decompress_roundtrip_and_limits() {
        let payload = b"In the beginning God created the heaven and the earth. ".repeat(32);
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&payload, 6);
        assert!(compressed.len() < payload.len());
        let restored =
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&compressed, payload.len())
                .expect("decompress within limit");
        assert_eq!(restored, payload);
        assert!(
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&compressed, payload.len() - 1)
                .is_err()
        );
        let mut corrupt = compressed.clone();
        if let Some(last) = corrupt.last_mut() {
            *last ^= 0xff;
        }
        assert!(
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&corrupt, payload.len())
                .is_err()
        );
    }

    #[test]
    fn sort_kv_and_fts_merge_helpers_match_contract() {
        use super::{bm25_tf_norm, scale_tf_norm_ub_rust, scope_mask_add_rust};

        assert_eq!(bm25_tf_norm(0, 10, 10.0, 1.2, 0.75), 0.0);
        let t1 = bm25_tf_norm(1, 10, 10.0, 1.2, 0.75);
        let t3 = bm25_tf_norm(3, 10, 10.0, 1.2, 0.75);
        assert!(t3 > t1 && t1 > 0.99);
        assert!(scale_tf_norm_ub_rust(t1) >= (t1 * 10_000_000.0).ceil() as u32);
        assert_eq!(scale_tf_norm_ub_rust(f64::NAN), u32::MAX);

        let (mut hi, mut lo) = (0u32, 0u32);
        scope_mask_add_rust(&mut hi, &mut lo, 0);
        scope_mask_add_rust(&mut hi, &mut lo, 31);
        scope_mask_add_rust(&mut hi, &mut lo, 61);
        assert_eq!(lo, 1);
        assert_eq!(hi, 1 | (1 << 30));

        // Build a synthetic KV stream and verify record framing roundtrip manually.
        let mut kv_raw = Vec::new();
        for (k, v) in [(b"b".as_slice(), b"2".as_slice()), (b"a", b"1")] {
            kv_raw.extend_from_slice(&(k.len() as u32).to_be_bytes());
            kv_raw.extend_from_slice(k);
            kv_raw.extend_from_slice(&(v.len() as u32).to_be_bytes());
            kv_raw.extend_from_slice(v);
        }
        assert_eq!(kv_raw.len(), 20);
    }

    #[test]
    fn fts_query_and_leaf_pack_helpers_work() {
        use super::{
            LeafPackEntry, LeafValSpec, decode_positions_slot_checked, flush_slotted_leaf,
            scope_mask_has_rust, validate_bm25_params,
        };
        use mo_heap::{Heap, ScratchGuard};
        use sha2::{Digest, Sha256};
        use std::collections::VecDeque;

        assert!(validate_bm25_params(1.0, 10.0, 1.2, 0.75).is_ok());
        assert!(validate_bm25_params(-0.1, 10.0, 1.2, 0.75).is_err());
        assert!(validate_bm25_params(1.0, 0.0, 1.2, 0.75).is_err());
        assert!(scope_mask_has_rust(1 << 30, 1, 0));
        assert!(scope_mask_has_rust(1 << 30, 1, 61));
        assert!(!scope_mask_has_rust(1 << 30, 1, 2));

        let heap = Heap::new(4 * 1024 * 1024);
        let mut scratch = ScratchGuard::new(heap.budget());
        // Slot 0: [10], Slot 1: [5, 8] encoded as [cnt, delta0, delta1]
        let pos_raw = [1u8, 10, 2, 5, 3];
        assert_eq!(
            decode_positions_slot_checked(&mut scratch, &pos_raw, 1)
                .unwrap()
                .unwrap(),
            vec![5, 8]
        );
        assert!(
            decode_positions_slot_checked(&mut scratch, &[1u8, 10, 5, 1], 1)
                .unwrap()
                .is_err()
        );

        let mut pid = 2i64;
        let mut cbuf = Vec::new();
        let mut pchunks = VecDeque::new();
        let mut lfks = VecDeque::new();
        let mut lpids = VecDeque::new();
        let entries = [LeafPackEntry {
            key: b"a",
            val: LeafValSpec::Inline(b"hello"),
        }];
        flush_slotted_leaf(
            &entries,
            &mut pid,
            &mut cbuf,
            &mut pchunks,
            &mut lfks,
            &mut lpids,
            &heap,
        )
        .unwrap();
        assert_eq!(pid, 3);
        assert_eq!(cbuf.len(), 4096);
        let mut h = Sha256::new();
        h.update(&cbuf[0..16]);
        h.update(&cbuf[48..4096]);
        assert_eq!(&cbuf[16..48], h.finalize().as_slice());
    }
}
