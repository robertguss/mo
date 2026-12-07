use std::io::{Read, Write};

use flate2::Compression;
use flate2::bufread::{MultiGzDecoder, ZlibDecoder};
use flate2::write::{GzEncoder, ZlibEncoder};
use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::MO_LIMIT_FILE_IO_BYTES;
use mo_heap::{Heap, ScratchGuard, Value};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use ruzstd::encoding::{CompressionLevel, compress_to_vec};

use crate::PrimError;

enum DecodeError {
    OutputLimit,
    InvalidData(String),
}

impl From<std::io::Error> for DecodeError {
    fn from(error: std::io::Error) -> Self {
        Self::InvalidData(error.to_string())
    }
}

fn read_limited(
    mut reader: impl Read,
    output: &mut Vec<u8>,
    limit: usize,
    scratch: &mut ScratchGuard,
) -> Result<Result<(), DecodeError>, PrimError> {
    let mut chunk = [0; 8192];
    loop {
        let remaining = limit - output.len();
        let request = chunk.len().min(remaining + 1);
        let count = match reader.read(&mut chunk[..request]) {
            Ok(0) => return Ok(Ok(())),
            Ok(count) => count,
            Err(error) => return Ok(Err(error.into())),
        };
        if count > remaining {
            return Ok(Err(DecodeError::OutputLimit));
        }
        scratch.charge(count)?;
        output.extend_from_slice(&chunk[..count]);
    }
}

fn read_zstd(
    mut input: &[u8],
    output: &mut Vec<u8>,
    limit: usize,
    max_window: u64,
    scratch: &mut ScratchGuard,
) -> Result<Result<(), DecodeError>, PrimError> {
    if input.is_empty() {
        return Ok(Err(DecodeError::InvalidData(
            "expected a Zstandard frame".into(),
        )));
    }
    while !input.is_empty() {
        let mut decoder = FrameDecoder::new();
        decoder.set_max_window_size(max_window);
        let frame = StreamingDecoder::new_with_decoder(&mut input, &mut decoder);
        match frame {
            Ok(frame) => {
                if let Err(error) = read_limited(frame, output, limit, scratch)? {
                    return Ok(Err(error));
                }
            }
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                length,
                ..
            })) => {
                let Some(rest) = input.get(length as usize..) else {
                    return Ok(Err(DecodeError::InvalidData(
                        "truncated skippable frame".into(),
                    )));
                };
                input = rest;
            }
            Err(error) => return Ok(Err(DecodeError::InvalidData(error.to_string()))),
        }
    }
    Ok(Ok(()))
}

fn gzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

fn deflate(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

const ERR_INVALID_LIMIT: u32 = 0;
const ERR_OUTPUT_LIMIT: u32 = 1;
const ERR_INVALID_DATA: u32 = 2;

fn make_compress_err(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    tag: u32,
    fields: Vec<Value>,
) -> Result<Value, PrimError> {
    let err_ty = types.get(result_ty).cases[1].fields[0].ty;
    let err_val = heap.make_case(types, err_ty, tag, fields)?;
    Ok(heap.make_result(types, result_ty, Err(err_val))?)
}

pub(crate) fn call(
    heap: &Heap,
    types: &TypeTable,
    prim: PrimId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, PrimError> {
    let input = args[0].as_bytes();
    let encoded = match prim {
        PrimId::CompressGzip => gzip(input),
        PrimId::CompressDeflate => deflate(input),
        PrimId::CompressZstdCompress => Ok(compress_to_vec(input, CompressionLevel::Fastest)),
        PrimId::CompressGunzip | PrimId::CompressInflate | PrimId::CompressZstdDecompress => {
            let raw_limit = args[1].as_int();
            let Ok(limit) = usize::try_from(raw_limit) else {
                return make_compress_err(
                    heap,
                    types,
                    result_ty,
                    ERR_INVALID_LIMIT,
                    vec![Value::Int(raw_limit)],
                );
            };
            if limit > MO_LIMIT_FILE_IO_BYTES as usize {
                return make_compress_err(
                    heap,
                    types,
                    result_ty,
                    ERR_INVALID_LIMIT,
                    vec![Value::Int(raw_limit)],
                );
            }
            let budget_left = heap.budget().limit().saturating_sub(heap.budget().used()) as u64;
            let max_window = (limit as u64)
                .clamp(128 * 1024, MO_LIMIT_FILE_IO_BYTES)
                .min(budget_left);
            let mut output = Vec::new();
            let mut scratch = ScratchGuard::new(heap.budget());
            let decoded = match prim {
                PrimId::CompressGunzip => {
                    read_limited(MultiGzDecoder::new(input), &mut output, limit, &mut scratch)?
                }
                PrimId::CompressInflate => {
                    let mut reader = ZlibDecoder::new(input);
                    match read_limited(&mut reader, &mut output, limit, &mut scratch)? {
                        Ok(()) if !reader.get_ref().is_empty() => Err(DecodeError::InvalidData(
                            "trailing bytes after zlib data".into(),
                        )),
                        result => result,
                    }
                }
                PrimId::CompressZstdDecompress => {
                    read_zstd(input, &mut output, limit, max_window, &mut scratch)?
                }
                _ => unreachable!("compression operation was handled before reading the limit"),
            };
            drop(scratch);
            return match decoded {
                Ok(()) => {
                    let out = heap.alloc_bytes(output)?;
                    Ok(heap.make_result(types, result_ty, Ok(out))?)
                }
                Err(DecodeError::OutputLimit) => make_compress_err(
                    heap,
                    types,
                    result_ty,
                    ERR_OUTPUT_LIMIT,
                    vec![Value::Int(raw_limit)],
                ),
                Err(DecodeError::InvalidData(reason)) => {
                    let text = heap.alloc_text(reason)?;
                    make_compress_err(heap, types, result_ty, ERR_INVALID_DATA, vec![text])
                }
            };
        }
        _ => unreachable!("unexpected compression primitive {prim:?}"),
    };
    match encoded {
        Ok(bytes) => {
            let out = heap.alloc_bytes(bytes)?;
            Ok(heap.make_result(types, result_ty, Ok(out))?)
        }
        Err(error) => {
            let text = heap.alloc_text(error.to_string())?;
            make_compress_err(heap, types, result_ty, ERR_INVALID_DATA, vec![text])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_bytecode::{LayoutDef, LayoutKind, NO_INDEX, TypeCase, TypeDef, TypeField, TypeKind};

    fn compress_types() -> (TypeTable, u32) {
        let base = |kind: TypeKind| TypeDef {
            kind,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: false,
            has_fields: false,
        };
        let bytes_ty = base(TypeKind::Bytes);
        let text_ty = base(TypeKind::Text);
        let int_ty = base(TypeKind::Int);
        let err_ty = TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: Some("Compress.CompressError".into()),
            fields: Vec::new(),
            cases: vec![
                TypeCase {
                    name_idx: 0,
                    name: "InvalidLimit".into(),
                    fields: vec![TypeField {
                        name_idx: Some(0),
                        name: Some("limit".into()),
                        ty: 2,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 1,
                    name: "OutputLimit".into(),
                    fields: vec![TypeField {
                        name_idx: Some(1),
                        name: Some("limit".into()),
                        ty: 2,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 2,
                    name: "InvalidData".into(),
                    fields: vec![TypeField {
                        name_idx: Some(2),
                        name: Some("reason".into()),
                        ty: 1,
                    }],
                    unnamed: false,
                },
            ],
            is_reference: false,
            has_fields: true,
        };
        let res_bytes = TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: Some("Result".into()),
            fields: Vec::new(),
            cases: vec![
                TypeCase {
                    name_idx: 0,
                    name: "Ok".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: None,
                        ty: 0,
                    }],
                    unnamed: true,
                },
                TypeCase {
                    name_idx: 1,
                    name: "Error".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: None,
                        ty: 3,
                    }],
                    unnamed: true,
                },
            ],
            is_reference: false,
            has_fields: true,
        };
        let layouts = vec![LayoutDef {
            kind: LayoutKind::Case,
            ty: 4,
            case_index: 1,
            function: NO_INDEX,
            fields: vec![3],
        }];
        let types = TypeTable::finish(vec![bytes_ty, text_ty, int_ty, err_ty, res_bytes], layouts)
            .expect("type table");
        (types, 4)
    }

    #[test]
    fn compress_round_trip_output_limit_and_invalid_inputs() {
        let (types, result_ty) = compress_types();
        let heap = Heap::new(4 * 1024 * 1024);
        let payload = b"mo compression payload ".repeat(32);
        let input = heap.alloc_bytes(payload.clone()).expect("alloc input");

        for (enc, dec) in [
            (PrimId::CompressGzip, PrimId::CompressGunzip),
            (PrimId::CompressDeflate, PrimId::CompressInflate),
            (PrimId::CompressZstdCompress, PrimId::CompressZstdDecompress),
        ] {
            let compressed =
                call(&heap, &types, enc, result_ty, std::slice::from_ref(&input)).expect("enc");
            assert_eq!(compressed.as_tag(), 0);
            let encoded_bytes = heap.extract_case_field(&types, result_ty, &compressed, 0, 0);

            let decoded = call(
                &heap,
                &types,
                dec,
                result_ty,
                &[encoded_bytes.clone(), Value::Int(payload.len() as i64)],
            )
            .expect("dec");
            assert_eq!(decoded.as_tag(), 0);
            let decoded_bytes = heap.extract_case_field(&types, result_ty, &decoded, 0, 0);
            assert_eq!(decoded_bytes.as_bytes(), payload.as_slice());

            let too_small = call(
                &heap,
                &types,
                dec,
                result_ty,
                &[
                    encoded_bytes.clone(),
                    Value::Int((payload.len() - 1) as i64),
                ],
            )
            .expect("limit dec");
            assert_eq!(too_small.as_tag(), 1);
            let err_val = heap.extract_case_field(&types, result_ty, &too_small, 1, 0);
            assert_eq!(err_val.as_tag(), ERR_OUTPUT_LIMIT);

            let bad_limit = call(
                &heap,
                &types,
                dec,
                result_ty,
                &[encoded_bytes, Value::Int(-1)],
            )
            .expect("neg limit");
            assert_eq!(bad_limit.as_tag(), 1);
            let err_val = heap.extract_case_field(&types, result_ty, &bad_limit, 1, 0);
            assert_eq!(err_val.as_tag(), ERR_INVALID_LIMIT);

            let corrupt = heap
                .alloc_bytes(vec![0xff, 0x00, 0xaa, 0x55])
                .expect("corrupt");
            let invalid = call(&heap, &types, dec, result_ty, &[corrupt, Value::Int(1024)])
                .expect("invalid dec");
            assert_eq!(invalid.as_tag(), 1);
            let err_val = heap.extract_case_field(&types, result_ty, &invalid, 1, 0);
            assert_eq!(err_val.as_tag(), ERR_INVALID_DATA);
        }

        let tight_heap = Heap::new(256 * 1024);
        let zstd_bomb = tight_heap
            .alloc_bytes(vec![
                0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00, 0x28, 0xb5, 0x2f, 0xfd, 0x00,
                0x70, 0x01, 0x00, 0x00,
            ])
            .expect("zstd bomb bytes");
        let bomb_res = call(
            &tight_heap,
            &types,
            PrimId::CompressZstdDecompress,
            result_ty,
            &[zstd_bomb, Value::Int(64)],
        )
        .expect("zstd multi-frame bomb must return InvalidData instead of allocating 16 MiB");
        assert_eq!(bomb_res.as_tag(), 1);
        let bomb_err = tight_heap.extract_case_field(&types, result_ty, &bomb_res, 1, 0);
        assert_eq!(bomb_err.as_tag(), ERR_INVALID_DATA);
    }
}
