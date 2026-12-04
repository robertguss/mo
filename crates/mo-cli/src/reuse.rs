use mo_base::render::{DisplayMetrics, RenderLimitError, RenderWriter, TerminalEncoding};
use mo_bytecode::{BytecodeFile, OPCODE_MASK, ParamOwnership};
use mo_def::Opcode;
use mo_def::limits::MO_LIMIT_BYTECODE_TEXT_SIZE;

pub(crate) fn render(file: &BytecodeFile, json: bool) -> Result<Vec<u8>, RenderLimitError> {
    let mut out = RenderWriter::new(
        MO_LIMIT_BYTECODE_TEXT_SIZE as usize,
        TerminalEncoding::Utf8,
        DisplayMetrics::BASIC,
    );
    for (id, function) in file.functions.iter().enumerate() {
        let name = file.function_name(id as u32);
        let module = file.string(file.modules[function.module as usize].name);
        if json {
            out.text("{\"kind\":\"reuse\",\"module\":");
            out.json_str(module);
            out.text(",\"function\":");
            out.json_str(name);
            out.text(",\"parameters\":[");
        } else {
            out.safe_str(name);
            out.text(" (");
        }
        for (position, parameter) in function.parameters.iter().enumerate() {
            if position != 0 {
                out.text(if json { "," } else { ", " });
            }
            let ownership = match parameter.ownership {
                ParamOwnership::Owned => "owned",
                ParamOwnership::Borrowed => "borrowed",
            };
            if json {
                out.json_str(ownership);
            } else {
                out.text(ownership);
            }
        }
        out.text(if json { "],\"instructions\":[" } else { ")\n" });
        let mut pc = 0;
        let mut first = true;
        let (mut resets, mut reuses, mut allocations) = (0, 0, 0);
        while pc < function.code.len() {
            let head = function.code[pc];
            let Some(info) = Opcode::find(head & OPCODE_MASK) else {
                unreachable!("verified bytecode contains known opcodes");
            };
            let (label, token_index) = match info.opcode {
                Opcode::Reset => ("RESET", Some(pc + 1)),
                Opcode::Reuse => ("REUSE", Some(pc + 2)),
                Opcode::Construct => ("CONSTRUCT", None),
                Opcode::MakeCase => {
                    let ty = function.code[pc + 2];
                    let case = function.code[pc + 3];
                    if file.types.case_shape(ty, case) == mo_bytecode::CaseShape::Boxed {
                        ("MAKE_CASE", None)
                    } else {
                        ("", None)
                    }
                }
                Opcode::SetField => ("SET_FIELD", None),
                _ => ("", None),
            };
            match label {
                "RESET" => resets += 1,
                "REUSE" => reuses += 1,
                "CONSTRUCT" | "MAKE_CASE" => allocations += 1,
                _ => {}
            }
            if !label.is_empty() {
                if json {
                    if !first {
                        out.text(",");
                    }
                    out.text("{\"opcode\":");
                    out.json_str(label);
                    out.text(",\"pc\":");
                    out.u64_dec(pc as u64);
                    if let Some(index) = token_index {
                        out.text(",\"token\":");
                        out.u64_dec(u64::from(function.code[index]));
                    }
                    if let Some((source, start, end)) = file.find_span(id as u32, pc as u32) {
                        out.text(",\"span\":{\"file\":");
                        out.json_bytes(&file.files[source as usize]);
                        out.text(",\"start\":");
                        out.u64_dec(u64::from(start));
                        out.text(",\"end\":");
                        out.u64_dec(u64::from(end));
                        out.text("}");
                    }
                    out.text("}");
                } else {
                    out.text("  ");
                    out.text(label);
                    out.text(" @ ");
                    out.u64_dec(pc as u64);
                    if let Some(index) = token_index {
                        out.text(" r");
                        out.u64_dec(u64::from(function.code[index]));
                    }
                    if let Some((source, start, end)) = file.find_span(id as u32, pc as u32) {
                        out.text("  ");
                        out.safe_bytes(&file.files[source as usize]);
                        out.text(" ");
                        out.u64_dec(u64::from(start));
                        out.text("..");
                        out.u64_dec(u64::from(end));
                    }
                    out.text("\n");
                }
                first = false;
            }
            pc += 1 + usize::from(info.fixed_count) + (head >> 16) as usize;
        }
        if json {
            out.text("],\"resets\":");
            out.u64_dec(resets);
            out.text(",\"reuses\":");
            out.u64_dec(reuses);
            out.text(",\"allocations\":");
            out.u64_dec(allocations);
            out.text("}\n");
        } else {
            out.text("  ");
            out.u64_dec(reuses);
            out.text(" reuses, ");
            out.u64_dec(allocations);
            out.text(" allocations\n");
        }
    }
    out.finish()
}
