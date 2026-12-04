use std::io::Write;
use std::path::Path;
use std::process::Command as Process;

use mo_base::{SourceMap, Span};
use mo_service::JsonValue;
use mo_service::binary::push_json_string;

use crate::analysis::{Analysis, WorkspaceCache, file_index, hit_at, references};
use crate::cli::{Cli, Command};
use crate::fs_util::bytes_to_path;
use crate::ide::rename_spans;
use crate::index::render_program_index;
use crate::jsonrpc::{arg_string, arg_u64, field, serve_mcp};
use crate::render::{write_diagnostics, write_version};

const INSTRUCTIONS: &str = "Tools over the Mo compiler. Records are the newline-delimited JSON of \
`mo <command> --json`; lines and columns are 1-based. Read `mo guide` for the language.";

const POSITION: &str = "\"file\":{\"type\":\"string\"},\"line\":{\"type\":\"integer\"},\"column\":{\"type\":\"integer\"},\"entry\":{\"type\":\"string\",\"description\":\"program entry file when it is not `file`\"},\"text\":{\"type\":\"string\",\"description\":\"Unsaved source for file\"}},\"required\":[\"file\",\"line\",\"column\"]}}";

const OVERLAY: &str = r#","entry":{"type":"string"},"text":{"type":"string","description":"Unsaved source for file"}"#;

fn tools_list() -> String {
    let file_tool = |name: &str, description: &str, extra: &str| {
        format!(
            "{{\"name\":\"{name}\",\"description\":\"{description}\",\"inputSchema\":{{\"type\":\"object\",\"properties\":{{\"file\":{{\"type\":\"string\"}}{extra}}},\"required\":[\"file\"]}}}}"
        )
    };
    let position_tool = |name: &str, description: &str| {
        format!(
            "{{\"name\":\"{name}\",\"description\":\"{description}\",\"inputSchema\":{{\"type\":\"object\",\"properties\":{{{POSITION}"
        )
    };
    let tools = [
        String::from(
            r#"{"name":"mo_doc","description":"Look up a library signature or CLI topic","inputSchema":{"type":"object","properties":{"query":{"type":"string"},"list":{"type":"boolean"}}}}"#,
        ),
        file_tool(
            "mo_check",
            "Check a program; returns diagnostic records",
            OVERLAY,
        ),
        file_tool(
            "mo_test",
            "Run a program's examples, promises and tests; returns result records",
            ",\"only\":{\"type\":\"string\",\"description\":\"run only checks matching this name\"}",
        ),
        file_tool(
            "mo_fix",
            "Apply the compiler's unambiguous fixes to a file in place",
            "",
        ),
        file_tool(
            "mo_symbols",
            "Index a program: modules, types, functions, call edges and specs; returns diagnostic records on check failure",
            OVERLAY,
        ),
        file_tool(
            "mo_diff",
            "Report authority, wire, state and contract changes; `file` is the new revision",
            ",\"old\":{\"type\":\"string\",\"description\":\"old revision; defaults to Git HEAD\"}",
        ),
        file_tool(
            "mo_replay",
            "Replay a recorded .motrace offline, optionally against a revised source",
            ",\"fix\":{\"type\":\"string\",\"description\":\"revised source file\"}",
        ),
        position_tool(
            "mo_type_at",
            "Type of the expression at a position, and where what it names is defined",
        ),
        position_tool("mo_hover", "Read the type at a source position"),
        position_tool(
            "mo_definition",
            "Locate the definition at a source position",
        ),
        file_tool(
            "mo_diagnostics",
            "Check an in-progress source file",
            OVERLAY,
        ),
        String::from(
            r#"{"name":"mo_rename","description":"Compute edits to rename a symbol","inputSchema":{"type":"object","properties":{"file":{"type":"string"},"entry":{"type":"string"},"line":{"type":"integer"},"column":{"type":"integer"},"newName":{"type":"string"}},"required":["file","line","column","newName"]}}"#,
        ),
        position_tool(
            "mo_references",
            "Every use of the function, type, constant or local named at a position",
        ),
    ];
    format!("{{\"tools\":[{}]}}", tools.join(","))
}

fn run_mo(library: Option<&[u8]>, args: &[&str]) -> (String, bool) {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return (format!("cannot find the mo executable: {error}"), true),
    };
    let mut process = Process::new(exe);
    process.args(args);
    if let Some(dir) = library {
        process.arg("--lib").arg(bytes_to_path(dir).as_ref());
    }
    match process.output() {
        Ok(done) => {
            let mut text = String::from_utf8_lossy(&done.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&done.stderr));
            (text, !matches!(done.status.code(), Some(0 | 1)))
        }
        Err(error) => (format!("cannot run mo: {error}"), true),
    }
}

pub(crate) fn push_span(out: &mut String, sources: &SourceMap, span: Span) {
    let (Some(file), Some(start), Some(end)) = (
        sources.get(span.file),
        sources.position(span.file, span.start),
        sources.position(span.file, span.end),
    ) else {
        out.push_str("null");
        return;
    };
    out.push_str("{\"file\":");
    push_json_string(out, &file.path_lossy());
    out.push_str(&format!(
        ",\"line\":{},\"column\":{},\"end_line\":{},\"end_column\":{}}}",
        start.line, start.column, end.line, end.column
    ));
}

fn offset_at(sources: &SourceMap, file: u32, line: u32, column: u32) -> Option<u32> {
    let span = sources.line_span(file, line)?;
    let bytes = sources.get(file)?.bytes();
    let text = std::str::from_utf8(&bytes[span.start as usize..span.end as usize]).ok()?;
    let before: usize = text
        .chars()
        .take(column.saturating_sub(1) as usize)
        .map(char::len_utf8)
        .sum();
    Some(span.start + before as u32)
}

fn overlay(args: Option<&JsonValue>, file: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let text = arg_string(args, "text")?;
    let path = std::fs::canonicalize(file).unwrap_or_else(|_| file.into());
    Some((
        path.as_os_str().as_encoded_bytes().to_vec(),
        text.into_bytes(),
    ))
}

fn position_tool(
    cache: &mut WorkspaceCache,
    library: Option<&[u8]>,
    name: &str,
    args: Option<&JsonValue>,
) -> (String, bool) {
    let (Some(file), Some(line), Some(column)) = (
        arg_string(args, "file"),
        arg_u64(args, "line"),
        arg_u64(args, "column"),
    ) else {
        return (
            "missing required argument: file, line or column".to_string(),
            true,
        );
    };
    let entry = arg_string(args, "entry").unwrap_or_else(|| file.clone());
    let overlay = overlay(args, &file);
    let analysis = if name == "mo_references" || name == "mo_rename" {
        cache.analyze_with_specs(entry.as_bytes(), library, overlay.as_slice())
    } else {
        cache.analyze(entry.as_bytes(), library, overlay.as_slice())
    };
    if analysis.program.is_none() {
        return (
            "no module could be analyzed; run mo_check for diagnostics".to_string(),
            true,
        );
    }
    let hit = std::fs::canonicalize(Path::new(&file))
        .ok()
        .and_then(|real| file_index(&analysis.sources, &real))
        .and_then(|index| {
            let offset = offset_at(&analysis.sources, index, line as u32, column as u32)?;
            hit_at(&analysis, index, offset)
        });
    let Some(hit) = hit else {
        return ("nothing is named at this position".to_string(), true);
    };
    let mut out = String::new();
    if name == "mo_rename" {
        let Some(name) = arg_string(args, "newName") else {
            return ("missing required argument: newName".to_string(), true);
        };
        let Some(edits) = rename_spans(&analysis, &hit, &name) else {
            return ("cannot rename this symbol to that name".to_string(), true);
        };
        out.push_str(r#"{"edits":["#);
        for (i, span) in edits.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(r#"{"span":"#);
            push_span(&mut out, &analysis.sources, span);
            out.push_str(r#","newText":"#);
            push_json_string(&mut out, &name);
            out.push('}');
        }
        out.push_str("]}");
    } else if name == "mo_references" {
        out.push_str("{\"references\":[");
        for (i, span) in references(&analysis, &hit).into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_span(&mut out, &analysis.sources, span);
        }
        out.push_str("]}");
    } else {
        out.push_str("{\"type\":");
        push_json_string(&mut out, &hit.ty);
        out.push_str(",\"span\":");
        push_span(&mut out, &analysis.sources, hit.span);
        out.push_str(",\"definition\":");
        match hit.definition {
            Some(span) => push_span(&mut out, &analysis.sources, span),
            None => out.push_str("null"),
        }
        out.push('}');
    }
    (out, false)
}

fn call_tool(
    cache: &mut WorkspaceCache,
    library: Option<&[u8]>,
    name: &str,
    args: Option<&JsonValue>,
) -> (String, bool) {
    if name == "mo_doc" {
        let query = arg_string(args, "query");
        let list = matches!(field(args, "list"), Some(JsonValue::Bool(true)));
        return crate::doc::lookup(query.as_deref(), list, false).map_or_else(
            || ("unknown documentation query".to_string(), true),
            |text| (text, false),
        );
    }
    if matches!(
        name,
        "mo_type_at" | "mo_references" | "mo_hover" | "mo_definition" | "mo_rename"
    ) {
        return position_tool(cache, library, name, args);
    }
    let Some(file) = arg_string(args, "file") else {
        return ("missing required argument: file".to_string(), true);
    };
    let extra = |key: &str| arg_string(args, key);
    match name {
        "mo_check" | "mo_diagnostics" | "mo_symbols" => {
            let entry = arg_string(args, "entry").unwrap_or_else(|| file.clone());
            let overlay = overlay(args, &file);
            let mut analysis = if name == "mo_symbols" {
                cache.analyze_with_specs(entry.as_bytes(), library, overlay.as_slice())
            } else {
                cache.analyze(entry.as_bytes(), library, overlay.as_slice())
            };
            if name == "mo_symbols"
                && !analysis.diags.has_any()
                && let Some(program) = &analysis.program
            {
                return (render_program_index(program, &analysis.sources), false);
            }
            (diagnostic_records(&mut analysis), false)
        }
        "mo_test" => match extra("only") {
            Some(only) => run_mo(library, &["test", "--json", "--only", &only, &file]),
            None => run_mo(library, &["test", "--json", &file]),
        },
        "mo_fix" => run_mo(library, &["fix", &file]),
        "mo_diff" => match extra("old") {
            Some(old) => run_mo(library, &["diff", "--json", &old, &file]),
            None => run_mo(library, &["diff", "--json", &file]),
        },
        "mo_replay" => match extra("fix") {
            Some(fix) => run_mo(library, &["replay", "--json", "--fix", &fix, &file]),
            None => run_mo(library, &["replay", "--json", &file]),
        },
        other => (format!("unknown tool: {other}"), true),
    }
}

fn diagnostic_records(analysis: &mut Analysis) -> String {
    let mut out = Vec::new();
    let _ = write_version(&mut out, Command::Check);
    let _ = write_diagnostics(
        &mut out,
        &mut std::io::sink(),
        true,
        Command::Check,
        &analysis.sources,
        &mut analysis.diags,
        None,
    );
    String::from_utf8_lossy(&out).into_owned()
}

pub fn run_mcp(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let library = cli.library.as_deref();
    let mut cache = WorkspaceCache::default();
    serve_mcp(
        "mo",
        Some(INSTRUCTIONS),
        &tools_list(),
        &mut |name, args| call_tool(&mut cache, library, name, args),
        output,
        errors,
    )
}
