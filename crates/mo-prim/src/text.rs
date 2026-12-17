use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fmt::Write as _;

use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::{MO_LIMIT_FILE_IO_BYTES, MO_LIMIT_VALUE_BYTES};
use mo_heap::bigint::{BigInt, BigIntError};
use mo_heap::decimal::DECIMAL_MAX;
use mo_heap::print::value_print;
use mo_heap::{Heap, InlinePayload, ScratchGuard, Value};

use crate::{PrimError, check_value_bytes_fit};

#[inline]
pub fn is_ascii_white_byte(b: u8) -> bool {
    b == b' ' || (9..=13).contains(&b)
}

#[inline]
pub fn ascii_trim_range(bytes: &[u8], trim_start: bool, trim_end: bool) -> (usize, usize) {
    let mut start = 0usize;
    let mut end = bytes.len();
    if trim_start {
        while start < end && is_ascii_white_byte(bytes[start]) {
            start += 1;
        }
    }
    if trim_end {
        while end > start && is_ascii_white_byte(bytes[end - 1]) {
            end -= 1;
        }
    }
    (start, end)
}

pub fn text_words_value(heap: &Heap, text: &str) -> Result<Value, mo_heap::HeapError> {
    let bytes = text.as_bytes();
    let mut items = Vec::new();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if is_ascii_white_byte(b) {
            if i > start {
                items.push(heap.alloc_text(text[start..i].to_string())?);
            }
            start = i + 1;
        }
    }
    if start < bytes.len() {
        items.push(heap.alloc_text(text[start..].to_string())?);
    }
    heap.alloc_list_from_vec(items)
}

fn is_ascii_white(c: u32) -> bool {
    c == u32::from(b' ') || (9..=13).contains(&c)
}

fn ordering_value(ord: Ordering) -> Value {
    let tag = match ord {
        Ordering::Less => 0,
        Ordering::Equal => 1,
        Ordering::Greater => 2,
    };
    Value::inline_choice(tag, InlinePayload::Empty)
}

fn hex_digit_count(mut n: u32) -> usize {
    let mut digits = 1usize;
    while n >= 16 {
        n >>= 4;
        digits += 1;
    }
    digits
}

fn quote_prim(s: &str, delimiter: u8, heap: Option<&Heap>) -> Result<String, PrimError> {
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
    if let Some(h) = heap {
        h.check_alloc_bytes(len)?;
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

fn map_bigint_err(err: BigIntError) -> PrimError {
    match err {
        BigIntError::ExceedsValueBytes => {
            PrimError::OutOfMemory(Some("BigInt exceeds MO_LIMIT_VALUE_BYTES"))
        }
        _ => PrimError::OutOfMemory(None),
    }
}

pub fn parse_bigint_text(heap: &Heap, s: &[u8]) -> Result<Option<Value>, PrimError> {
    let negative = s.first() == Some(&b'-');
    let digits = if negative { &s[1..] } else { s };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Ok(None);
    }
    let mut acc_guard = ScratchGuard::new(heap.budget());
    if digits.len() <= 18 {
        let mut n: i64 = 0;
        for &d in digits {
            n = n * 10 + i64::from(d - b'0');
        }
        let big = BigInt::from_i64(if negative { -n } else { n });
        let (sign, mag) = big
            .to_canonical_bytes(&mut acc_guard)
            .map_err(map_bigint_err)?;
        return Ok(Some(heap.alloc_bigint(sign, mag)?));
    }
    let base = BigInt::from_i64(1_000_000_000_000_000_000);
    let mut acc = BigInt::zero();
    for chunk in digits.chunks(18) {
        let mut chunk_val: i64 = 0;
        let mut pow10: i64 = 1;
        for &d in chunk {
            chunk_val = chunk_val * 10 + i64::from(d - b'0');
            pow10 *= 10;
        }
        let mul_base = if chunk.len() == 18 {
            &base
        } else {
            &BigInt::from_i64(pow10)
        };
        let mut step_guard = ScratchGuard::new(heap.budget());
        let scaled = acc.mul(mul_base, &mut step_guard).map_err(map_bigint_err)?;
        let next = scaled
            .add(&BigInt::from_i64(chunk_val), &mut step_guard)
            .map_err(map_bigint_err)?;
        let next_bytes = next.limb_bytes();
        acc_guard.release(acc_guard.charged());
        drop(step_guard);
        acc_guard.charge(next_bytes)?;
        acc = next;
    }
    if negative && !acc.is_zero() {
        acc = acc.neg(&mut acc_guard).map_err(map_bigint_err)?;
    }
    let (sign, mag) = acc
        .to_canonical_bytes(&mut acc_guard)
        .map_err(map_bigint_err)?;
    Ok(Some(heap.alloc_bigint(sign, mag)?))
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

pub fn parse_int_str(s: &[u8]) -> Option<i64> {
    parse_int_or_decimal(s, (i64::MAX as u128) + 1, false).map(|v| v as i64)
}

pub fn parse_decimal_str(s: &[u8]) -> Option<i128> {
    parse_int_or_decimal(s, i128::MAX as u128, true)
}

pub fn parse_float(s: &str) -> Option<f64> {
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

fn canonical_nan_f64() -> f64 {
    f64::from_bits(0x7ff8_0000_0000_0000)
}

fn char_index_at_byte(text: &str, byte_index: usize) -> i64 {
    text[..byte_index].chars().count() as i64
}

fn make_pair_option(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    value: Option<(Value, Value)>,
) -> Result<Value, PrimError> {
    let Some((left, right)) = value else {
        return Ok(heap.make_option(types, result_ty, None)?);
    };
    let pair_ty = types.get(result_ty).cases[1].fields[0].ty;
    #[expect(
        clippy::expect_used,
        reason = "verified bytecode guarantees tuple layout for split_once"
    )]
    let layout = types
        .find_tuple_layout(pair_ty)
        .expect("tuple layout for split_once");
    let pair = heap.construct(types, layout, vec![left, right])?;
    Ok(heap.make_option(types, result_ty, Some(pair))?)
}

fn canonical_f32(a: f64) -> f32 {
    if a.is_nan() {
        f32::from_bits(0x7fc0_0000)
    } else {
        a as f32
    }
}

fn read_int_le<const N: usize>(bytes: &[u8], signed: bool) -> i64 {
    let mut raw = [0u8; 8];
    raw[..N].copy_from_slice(&bytes[..N]);
    let unsigned = u64::from_le_bytes(raw);
    match (N, signed) {
        (2, false) => i64::from(unsigned as u16),
        (4, false) => i64::from(unsigned as u32),
        _ => unsigned as i64,
    }
}

fn bytes_slice_at(bytes: &[u8], offset: i64, width: usize) -> Option<&[u8]> {
    if offset < 0 {
        return None;
    }
    let start = offset as usize;
    let end = start.checked_add(width)?;
    bytes.get(start..end)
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
            let q = quote_prim(args[0].as_text(), b'"', Some(heap))?;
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
            let text = args[0].as_text();
            let count = text.chars().count();
            heap.check_alloc_bytes(count.saturating_mul(std::mem::size_of::<Value>()))?;
            let items: VecDeque<Value> = text.chars().map(Value::Char).collect();
            Ok(heap.alloc_list(items)?)
        }
        PrimId::TextLines => {
            let text = args[0].as_text();
            let bytes = text.as_bytes();
            let mut items = Vec::new();
            let mut start = 0usize;
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'\n' {
                    let mut end = i;
                    if end > start && bytes[end - 1] == b'\r' {
                        end -= 1;
                    }
                    items.push(heap.alloc_text(text[start..end].to_string())?);
                    start = i + 1;
                }
            }
            if start < bytes.len() {
                items.push(heap.alloc_text(text[start..].to_string())?);
            }
            Ok(heap.alloc_list_from_vec(items)?)
        }
        PrimId::TextWords => Ok(text_words_value(heap, args[0].as_text())?),
        PrimId::TextSplit => {
            let text = args[0].as_text();
            let sep = args[1].as_text();
            if sep.is_empty() {
                return Err(PrimError::Outside("Text.split with an empty separator"));
            }
            let mut items = Vec::new();
            for part in text.split(sep) {
                items.push(heap.alloc_text(part.to_string())?);
            }
            Ok(heap.alloc_list_from_vec(items)?)
        }
        PrimId::TextTrim | PrimId::TextTrimStart | PrimId::TextTrimEnd => {
            let (start, end) = ascii_trim_range(
                args[0].as_text().as_bytes(),
                prim != PrimId::TextTrimEnd,
                prim != PrimId::TextTrimStart,
            );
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
            let rep = args[2].as_text();
            if pat.len() == 1 && rep.len() == 1 {
                let pat_b = pat.as_bytes()[0];
                let rep_b = rep.as_bytes()[0];
                return Ok(heap.text_replace_ascii_byte(&mut args[0], pat_b, rep_b)?);
            }
            let text = args[0].as_text();
            let Some(first) = text.find(pat) else {
                return Ok(std::mem::replace(&mut args[0], Value::Unit));
            };
            let mut final_len = text.len();
            let mut scan = first;
            loop {
                final_len = final_len
                    .checked_sub(pat.len())
                    .and_then(|n| n.checked_add(rep.len()))
                    .ok_or(PrimError::OutOfMemory(Some(
                        "result exceeds MO_LIMIT_VALUE_BYTES (u32 byte length)",
                    )))?;
                check_value_bytes_fit(final_len)?;
                let next_start = scan + pat.len();
                match text[next_start..].find(pat) {
                    Some(offset) => scan = next_start + offset,
                    None => break,
                }
            }
            heap.check_alloc_bytes(final_len)?;
            let mut out = String::with_capacity(final_len);
            let mut last = 0usize;
            let mut pos = first;
            loop {
                out.push_str(&text[last..pos]);
                out.push_str(rep);
                last = pos + pat.len();
                match text[last..].find(pat) {
                    Some(offset) => pos = last + offset,
                    None => break,
                }
            }
            out.push_str(&text[last..]);
            Ok(heap.alloc_text(out)?)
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
            let total = text.len().saturating_mul(count as usize);
            heap.check_alloc_bytes(total)?;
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
            heap.check_alloc_bytes(total)?;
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
                .map(|value| heap.decimal(value))
                .transpose()?;
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::TextToFloat => {
            let opt = parse_float(args[0].as_text()).map(Value::Float);
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::TextToBig => {
            let opt = parse_bigint_text(heap, args[0].as_text().as_bytes())?;
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::TextFromChars => {
            let list = args[0].as_list();
            let mut len = 0usize;
            for v in list {
                len = len.saturating_add(v.as_char().len_utf8());
                check_value_bytes_fit(len)?;
            }
            heap.check_alloc_bytes(len)?;
            let mut out = String::with_capacity(len);
            for v in list {
                out.push(v.as_char());
            }
            Ok(heap.alloc_text(out)?)
        }

        PrimId::TextFind | PrimId::TextRfind => {
            let text = args[0].as_text();
            let needle = args[1].as_text();
            let found = if prim == PrimId::TextFind {
                if needle.is_empty() {
                    Some(0)
                } else {
                    text.find(needle).map(|byte| char_index_at_byte(text, byte))
                }
            } else if needle.is_empty() {
                Some(text.chars().count() as i64)
            } else {
                text.rfind(needle)
                    .map(|byte| char_index_at_byte(text, byte))
            };
            Ok(heap.make_option(types, result_ty, found.map(Value::Int))?)
        }
        PrimId::TextSplitOnce | PrimId::TextRsplitOnce => {
            let text = args[0].as_text();
            let sep = args[1].as_text();
            if sep.is_empty() {
                return Err(PrimError::Outside(if prim == PrimId::TextSplitOnce {
                    "Text.split_once with an empty separator"
                } else {
                    "Text.rsplit_once with an empty separator"
                }));
            }
            let split = if prim == PrimId::TextSplitOnce {
                text.split_once(sep)
            } else {
                text.rsplit_once(sep)
            };
            let value = match split {
                Some((before, after)) => Some((
                    heap.alloc_text(before.to_string())?,
                    heap.alloc_text(after.to_string())?,
                )),
                None => None,
            };
            make_pair_option(heap, types, result_ty, value)
        }
        PrimId::TextSlice => {
            let from = args[1].as_int();
            let to = args[2].as_int();
            if from < 0 || to < 0 {
                return Err(PrimError::Outside("Text.slice with a negative index"));
            }
            let from_u = from as u64;
            let to_u = to as u64;
            if from_u >= to_u {
                return Ok(heap.text_slice(&mut args[0], 0, 0)?);
            }
            let text = args[0].as_text();
            let (start, end) = if text.is_ascii() {
                let len = text.len() as u64;
                (from_u.min(len) as usize, to_u.min(len) as usize)
            } else {
                let mut start_byte = text.len();
                let mut end_byte = text.len();
                for (char_idx, (byte_idx, _)) in text.char_indices().enumerate() {
                    let idx_u = char_idx as u64;
                    if idx_u == from_u {
                        start_byte = byte_idx;
                    }
                    if idx_u == to_u {
                        end_byte = byte_idx;
                        break;
                    }
                }
                (start_byte, end_byte)
            };
            if start >= end {
                return Ok(heap.text_slice(&mut args[0], 0, 0)?);
            }
            Ok(heap.text_slice(&mut args[0], start, end - start)?)
        }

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
            let q = quote_prim(s, b'\'', Some(heap))?;
            Ok(heap.alloc_text(q)?)
        }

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
        PrimId::BytesPush => {
            let byte = args[1].as_byte();
            check_value_bytes_fit(args[0].as_bytes().len().saturating_add(1))?;
            Ok(heap.bytes_push(&mut args[0], byte)?)
        }
        PrimId::BytesConcat => {
            let total = args[0]
                .as_bytes()
                .len()
                .saturating_add(args[1].as_bytes().len());
            check_value_bytes_fit(total)?;
            let [left, right, ..] = args else {
                unreachable!()
            };
            Ok(heap.bytes_concat(left, right)?)
        }
        PrimId::BytesFind => {
            let haystack = args[0].as_bytes();
            let needle = args[1].as_bytes();
            let from = args[2].as_int();
            if from < 0 {
                return Err(PrimError::Outside("Bytes.find with a negative index"));
            }
            if (from as u64) > haystack.len() as u64 {
                return Ok(heap.make_option(types, result_ty, None)?);
            }
            let start = from as usize;
            let found = if needle.is_empty() {
                Some(start)
            } else if needle.len() > haystack.len() - start {
                None
            } else {
                haystack[start..]
                    .windows(needle.len())
                    .position(|window| window == needle)
                    .map(|pos| start + pos)
            };
            Ok(heap.make_option(types, result_ty, found.map(|n| Value::Int(n as i64)))?)
        }
        PrimId::BytesJoin => {
            let list = args[0].as_list();
            let mut total = 0usize;
            for item in list {
                total = total.saturating_add(item.as_bytes().len());
                check_value_bytes_fit(total)?;
            }
            heap.check_alloc_bytes(total)?;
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
            heap.check_alloc_bytes(bytes.len() * 2)?;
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
            heap.check_alloc_bytes(bytes.len() / 2)?;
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
            heap.check_alloc_bytes(out_len)?;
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
            heap.check_alloc_bytes(out_len)?;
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
            heap.check_alloc_bytes(count as usize)?;
            Ok(heap.alloc_bytes(vec![0u8; count as usize])?)
        }
        PrimId::BytesFromList => {
            let list = args[0].as_list();
            heap.check_alloc_bytes(list.len())?;
            let bytes: Vec<u8> = list.iter().map(Value::as_byte).collect();
            Ok(heap.alloc_bytes(bytes)?)
        }
        PrimId::BytesToList => {
            let raw = args[0].as_bytes();
            heap.check_alloc_bytes(raw.len().saturating_mul(std::mem::size_of::<Value>()))?;
            let items: VecDeque<Value> = raw.iter().copied().map(Value::Byte).collect();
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
        PrimId::BytesFromU16Le => {
            let n = args[0].as_int();
            if !(0..=65535).contains(&n) {
                return Err(PrimError::Outside(
                    "Bytes.from_u16_le value outside 0 to 65535",
                ));
            }
            Ok(heap.alloc_bytes((n as u16).to_le_bytes().to_vec())?)
        }
        PrimId::BytesFromU32Le => {
            let n = args[0].as_int();
            if !(0..=4_294_967_295).contains(&n) {
                return Err(PrimError::Outside(
                    "Bytes.from_u32_le value outside 0 to 4294967295",
                ));
            }
            Ok(heap.alloc_bytes((n as u32).to_le_bytes().to_vec())?)
        }
        PrimId::BytesFromI64Le => Ok(heap.alloc_bytes(args[0].as_int().to_le_bytes().to_vec())?),
        PrimId::BytesU16LeAt | PrimId::BytesU32LeAt | PrimId::BytesI64LeAt => {
            let width = match prim {
                PrimId::BytesU16LeAt => 2,
                PrimId::BytesU32LeAt => 4,
                _ => 8,
            };
            let opt = bytes_slice_at(args[0].as_bytes(), args[1].as_int(), width).map(|slice| {
                let signed = width == 8;
                let value = match width {
                    2 => read_int_le::<2>(slice, signed),
                    4 => read_int_le::<4>(slice, signed),
                    _ => read_int_le::<8>(slice, signed),
                };
                Value::Int(value)
            });
            Ok(heap.make_option(types, result_ty, opt)?)
        }
        PrimId::BytesFromF32Be | PrimId::BytesFromF32Le => {
            let value = canonical_f32(args[0].as_float());
            let raw = if prim == PrimId::BytesFromF32Be {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            Ok(heap.alloc_bytes(raw.to_vec())?)
        }
        PrimId::BytesFromF64Be | PrimId::BytesFromF64Le => {
            let input = args[0].as_float();
            let value = if input.is_nan() {
                canonical_nan_f64()
            } else {
                input
            };
            let raw = if prim == PrimId::BytesFromF64Be {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            Ok(heap.alloc_bytes(raw.to_vec())?)
        }
        PrimId::BytesF32BeAt
        | PrimId::BytesF32LeAt
        | PrimId::BytesF64BeAt
        | PrimId::BytesF64LeAt => {
            let width = if matches!(prim, PrimId::BytesF32BeAt | PrimId::BytesF32LeAt) {
                4
            } else {
                8
            };
            let big_endian = matches!(prim, PrimId::BytesF32BeAt | PrimId::BytesF64BeAt);
            let opt = bytes_slice_at(args[0].as_bytes(), args[1].as_int(), width).map(|slice| {
                let mut value = if width == 4 {
                    let mut raw = [0u8; 4];
                    raw.copy_from_slice(slice);
                    let decoded = if big_endian {
                        f32::from_be_bytes(raw)
                    } else {
                        f32::from_le_bytes(raw)
                    };
                    f64::from(decoded)
                } else {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(slice);
                    if big_endian {
                        f64::from_be_bytes(raw)
                    } else {
                        f64::from_le_bytes(raw)
                    }
                };
                if value.is_nan() {
                    value = canonical_nan_f64();
                }
                Value::Float(value)
            });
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
        _ => unreachable!("unexpected text/char/bytes primitive {prim:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{call, quote_prim};
    use crate::PrimError;
    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{NO_INDEX, TypeDef, TypeKind};
    use mo_def::PrimId;
    use mo_heap::{Heap, Value};

    fn text_types() -> TypeTable {
        TypeTable::finish(
            vec![
                TypeDef {
                    kind: TypeKind::Text,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
                TypeDef {
                    kind: TypeKind::Bytes,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
            ],
            Vec::new(),
        )
        .expect("type table")
    }

    #[test]
    fn quote_prim_escapes_c0_c1_and_invisible_scalars() {
        let raw = "a\0\x07\x7f\u{80}\u{9f}\u{ad}\u{61c}\u{180e}\u{200b}\u{202e}\u{2060}\u{feff}\u{fff9}\u{e0001}\u{e0020}#{x}\\\"'\n\r\tz";
        let q = quote_prim(raw, b'"', None).expect("quote text");
        assert_eq!(
            q,
            "\"a\\u{0}\\u{7}\\u{7f}\\u{80}\\u{9f}\\u{ad}\\u{61c}\\u{180e}\\u{200b}\\u{202e}\\u{2060}\\u{feff}\\u{fff9}\\u{e0001}\\u{e0020}\\#{x}\\\\\\\"'\\n\\r\\tz\""
        );
        assert_eq!(
            quote_prim("\u{80}", b'\'', None).expect("c1 char"),
            "'\\u{80}'"
        );
        assert_eq!(
            quote_prim("\u{200b}", b'\'', None).expect("zwsp char"),
            "'\\u{200b}'"
        );
        assert_eq!(
            quote_prim("\u{202e}", b'\'', None).expect("bidi char"),
            "'\\u{202e}'"
        );
        assert_eq!(quote_prim("'", b'\'', None).expect("apos"), "'\\''");
        assert_eq!(quote_prim("\"", b'\'', None).expect("dquote"), "'\"'");
    }

    #[test]
    fn text_and_bytes_prims_enforce_heap_budget_before_large_allocations() {
        let types = text_types();
        let heap = Heap::new(16 * 1024);

        let a = heap.alloc_text("a".to_string()).expect("alloc a");
        let mut args = [a.clone(), Value::Int(2_000_000_000)];
        assert!(matches!(
            call(&heap, &types, PrimId::TextRepeat, &[], 0, &mut args),
            Err(PrimError::OutOfMemory(None))
        ));

        let mut pad_args = [a.clone(), Value::Int(2_000_000_000)];
        assert!(matches!(
            call(&heap, &types, PrimId::TextPadLeft, &[], 0, &mut pad_args),
            Err(PrimError::OutOfMemory(None))
        ));

        let big_src = heap.alloc_text("a".repeat(2000)).expect("alloc src");
        let big_rep = heap.alloc_text("b".repeat(2000)).expect("alloc rep");
        let mut rep_args = [big_src, a, big_rep];
        assert!(matches!(
            call(&heap, &types, PrimId::TextReplace, &[], 0, &mut rep_args),
            Err(PrimError::OutOfMemory(None))
        ));

        let mut zero_args = [Value::Int(1_000_000)];
        assert!(matches!(
            call(&heap, &types, PrimId::BytesZeroed, &[], 1, &mut zero_args),
            Err(PrimError::OutOfMemory(None))
        ));
    }

    #[test]
    fn text_slice_handles_ascii_and_multibyte_utf8_boundaries() {
        let types = text_types();
        let heap = Heap::new(64 * 1024);

        let ascii = heap.alloc_text("abcdef".to_string()).expect("ascii");
        let mut args = [ascii, Value::Int(1), Value::Int(4)];
        let sliced =
            call(&heap, &types, PrimId::TextSlice, &[], 0, &mut args).expect("slice ascii");
        assert_eq!(sliced.as_text(), "bcd");

        let utf8 = heap.alloc_text("αβγ😀δ".to_string()).expect("utf8");
        let mut args = [utf8.clone(), Value::Int(1), Value::Int(4)];
        let sliced = call(&heap, &types, PrimId::TextSlice, &[], 0, &mut args).expect("slice utf8");
        assert_eq!(sliced.as_text(), "βγ😀");

        let mut clamped = [utf8.clone(), Value::Int(3), Value::Int(99)];
        let tail = call(&heap, &types, PrimId::TextSlice, &[], 0, &mut clamped).expect("clamped");
        assert_eq!(tail.as_text(), "😀δ");

        let mut inverted = [utf8, Value::Int(4), Value::Int(2)];
        let empty =
            call(&heap, &types, PrimId::TextSlice, &[], 0, &mut inverted).expect("inverted");
        assert_eq!(empty.as_text(), "");
    }
}
