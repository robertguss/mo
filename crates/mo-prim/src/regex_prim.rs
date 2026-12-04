use std::cell::RefCell;
use std::collections::VecDeque;

use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::{
    MO_LIMIT_COLLECTION_SIZE, MO_LIMIT_REGEX_CACHE, MO_LIMIT_REGEX_PATTERN_BYTES,
    MO_LIMIT_VALUE_BYTES,
};
use mo_heap::{Heap, ScratchGuard, Value};
use regex_lite::Regex;

use crate::PrimError;

thread_local! {
    static CACHE: RefCell<VecDeque<Regex>> = const { RefCell::new(VecDeque::new()) };
}

fn cached(pattern: &str) -> Result<Regex, String> {
    if pattern.len() as u64 > MO_LIMIT_REGEX_PATTERN_BYTES {
        return Err("pattern exceeds MO_LIMIT_REGEX_PATTERN_BYTES".into());
    }
    CACHE.with_borrow_mut(|entries| {
        if let Some(pos) = entries.iter().position(|regex| regex.as_str() == pattern)
            && let Some(found) = entries.remove(pos)
        {
            entries.push_front(found.clone());
            return Ok(found);
        }
        let compiled = Regex::new(pattern).map_err(|error| error.to_string())?;
        if entries.len() >= MO_LIMIT_REGEX_CACHE as usize {
            entries.pop_back();
        }
        entries.push_front(compiled.clone());
        Ok(compiled)
    })
}

fn count_arg(count: i64) -> Result<usize, PrimError> {
    if count == -1 {
        return Ok(usize::MAX);
    }
    usize::try_from(count)
        .map_err(|_| PrimError::Outside("Regex match limit must be nonnegative or -1"))
}

fn capture_offsets(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    regex: &Regex,
    text: &str,
    limit: usize,
) -> Result<Value, PrimError> {
    let row_ty = types.get(result_ty).parameters[0];
    let group_ty = types.get(row_ty).parameters[0];
    let pair_ty = types.get(group_ty).cases[1].fields[0].ty;
    #[expect(
        clippy::expect_used,
        reason = "verified bytecode supplies an offset tuple layout"
    )]
    let layout = types
        .find_tuple_layout(pair_ty)
        .expect("regex capture offset tuple layout");
    let mut rows = VecDeque::new();
    for captures in regex.captures_iter(text).take(limit) {
        if rows.len() as u64 == MO_LIMIT_COLLECTION_SIZE {
            return Err(PrimError::OutOfMemory(Some("too many regex matches")));
        }
        let mut groups = VecDeque::new();
        for index in 0..captures.len() {
            let pair = captures
                .get(index)
                .map(|m| {
                    heap.construct(
                        types,
                        layout,
                        vec![Value::Int(m.start() as i64), Value::Int(m.end() as i64)],
                    )
                })
                .transpose()?;
            groups.push_back(heap.make_option(types, group_ty, pair)?);
        }
        rows.push_back(heap.alloc_list(groups)?);
    }
    Ok(heap.alloc_list(rows)?)
}

fn replace(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    regex: &Regex,
    text: &str,
    literal: &str,
    limit: usize,
) -> Result<Value, PrimError> {
    let mut size = text.len() as u64;
    for found in regex.find_iter(text).take(limit) {
        size = size - (found.end() - found.start()) as u64 + literal.len() as u64;
        if size > MO_LIMIT_VALUE_BYTES {
            let error = heap.alloc_text("regex replacement exceeds MO_LIMIT_VALUE_BYTES".into())?;
            return Ok(heap.make_result(types, result_ty, Err(error))?);
        }
    }
    let mut scratch = ScratchGuard::new(heap.budget());
    scratch.charge(size as usize)?;
    let mut output = String::with_capacity(size as usize);
    let mut cursor = 0;
    for found in regex.find_iter(text).take(limit) {
        output.push_str(&text[cursor..found.start()]);
        output.push_str(literal);
        cursor = found.end();
    }
    output.push_str(&text[cursor..]);
    drop(scratch);
    let output = heap.alloc_text(output)?;
    Ok(heap.make_result(types, result_ty, Ok(output))?)
}

pub(crate) fn call(
    heap: &Heap,
    types: &TypeTable,
    prim: PrimId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, PrimError> {
    let compiled = cached(args[0].as_text());
    if prim == PrimId::RegexValidateRaw {
        let error = compiled
            .err()
            .map(|error| heap.alloc_text(error))
            .transpose()?;
        return Ok(heap.make_option(types, result_ty, error)?);
    }
    let regex = compiled.map_err(|_| PrimError::Outside("an invalid compiled Regex"))?;
    let input = args[1].as_text();
    match prim {
        PrimId::RegexCapturesRaw => capture_offsets(
            heap,
            types,
            result_ty,
            &regex,
            input,
            count_arg(args[2].as_int())?,
        ),
        PrimId::RegexReplaceRaw => replace(
            heap,
            types,
            result_ty,
            &regex,
            input,
            args[2].as_text(),
            count_arg(args[3].as_int())?,
        ),
        PrimId::RegexSplitRaw => {
            let mut pieces = VecDeque::new();
            for piece in regex.split(input) {
                if pieces.len() as u64 == MO_LIMIT_COLLECTION_SIZE {
                    return Err(PrimError::OutOfMemory(Some("too many regex split fields")));
                }
                pieces.push_back(heap.alloc_text(piece.into())?);
            }
            Ok(heap.alloc_list(pieces)?)
        }
        _ => unreachable!("unexpected Regex primitive {prim:?}"),
    }
}
