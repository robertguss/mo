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
    scratch: &mut ScratchGuard,
) -> Result<Result<(), DecodeError>, PrimError> {
    if input.is_empty() {
        return Ok(Err(DecodeError::InvalidData(
            "expected a Zstandard frame".into(),
        )));
    }
    let mut decoder = FrameDecoder::new();
    decoder.set_max_window_size(MO_LIMIT_FILE_IO_BYTES);
    while !input.is_empty() {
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

pub(crate) fn call(
    heap: &Heap,
    types: &TypeTable,
    prim: PrimId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, PrimError> {
    let input = args[0].as_bytes();
    let encoded = match prim {
        PrimId::CompressGzipRaw => gzip(input),
        PrimId::CompressDeflateRaw => deflate(input),
        PrimId::CompressZstdCompressRaw => Ok(compress_to_vec(input, CompressionLevel::Fastest)),
        PrimId::CompressGunzipRaw
        | PrimId::CompressInflateRaw
        | PrimId::CompressZstdDecompressRaw => {
            let Ok(limit) = usize::try_from(args[1].as_int()) else {
                let error = heap.alloc_text("invalid_limit".into())?;
                return Ok(heap.make_result(types, result_ty, Err(error))?);
            };
            if limit > MO_LIMIT_FILE_IO_BYTES as usize {
                let error = heap.alloc_text("invalid_limit".into())?;
                return Ok(heap.make_result(types, result_ty, Err(error))?);
            }
            let mut output = Vec::new();
            let mut scratch = ScratchGuard::new(heap.budget());
            let decoded = match prim {
                PrimId::CompressGunzipRaw => {
                    read_limited(MultiGzDecoder::new(input), &mut output, limit, &mut scratch)?
                }
                PrimId::CompressInflateRaw => {
                    let mut reader = ZlibDecoder::new(input);
                    match read_limited(&mut reader, &mut output, limit, &mut scratch)? {
                        Ok(()) if !reader.get_ref().is_empty() => Err(DecodeError::InvalidData(
                            "trailing bytes after zlib data".into(),
                        )),
                        result => result,
                    }
                }
                PrimId::CompressZstdDecompressRaw => {
                    read_zstd(input, &mut output, limit, &mut scratch)?
                }
                _ => unreachable!("compression operation was handled before reading the limit"),
            };
            drop(scratch);
            let value = match decoded {
                Ok(()) => Ok(heap.alloc_bytes(output)?),
                Err(DecodeError::OutputLimit) => Err(heap.alloc_text("output_limit".into())?),
                Err(DecodeError::InvalidData(reason)) => Err(heap.alloc_text(reason)?),
            };
            return Ok(heap.make_result(types, result_ty, value)?);
        }
        _ => unreachable!("unexpected compression primitive {prim:?}"),
    };
    let value = match encoded {
        Ok(bytes) => Ok(heap.alloc_bytes(bytes)?),
        Err(error) => Err(heap.alloc_text(error.to_string())?),
    };
    Ok(heap.make_result(types, result_ty, value)?)
}
