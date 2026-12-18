use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mo_base::{
    DiagBag, Diagnostic, DisplayMetrics, RenderFormat, SourceMap, Span, TerminalEncoding,
    render_diagnostic_default,
};
use mo_bytecode::load as load_bytecode;
use mo_check::{
    CheckedBody, CheckedFuncId, CheckedFunction, CheckedProgram, CheckedSpecKind,
    FunctionSignature, LibraryMode, LoadOptions, ModuleId, ServiceReply, SourceTypeKind, SymRef,
    TypeId, capability_allowed, check_program, default_embedded_library, default_library_root,
    find_durable_actor, is_capability_name, load_bundle_with_template,
    load_program_bytes_with_black_box,
};
use mo_codegen::compile_services;
use mo_def::ErrorCode;
use mo_def::limits::{MO_CLI_CHECK_SIZE, MO_LIMIT_GIT_OUTPUT};
use mo_heap::saved::write_schema;
use mo_lower::lower_services;
use mo_service::binary::{hex_encode, push_json_string, sanitize_terminal_text, sha256_bytes};
use mo_syntax::{NodeId, SyntaxKind, SyntaxTree};
use mo_test::{
    CheckOutcome, GatedRun, TestConfig, TestTotals, append_function_name, run_gated, select_tests,
};

const UNICODE_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: mo_prim::unicode16::next_grapheme_bytes,
    display_width: mo_prim::unicode16::display_width_bytes,
};

pub struct DiffOptions<'a> {
    pub old_file: Option<&'a [u8]>,
    pub new_file: &'a [u8],
    pub data_dir: Option<&'a Path>,
    pub migration: Option<&'a str>,
    pub allow_alarms: bool,
    pub json: bool,
    pub library: Option<&'a Path>,
    pub version: &'a str,
}

struct TempDirGuard {
    path: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_git_capture(args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.external=",
        "-c",
        "credential.helper=",
        "-c",
        "submodule.recurse=false",
        "-c",
        "protocol.ext.allow=never",
    ])
    .args(args);
    for var in [
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_TEMPLATE_DIR",
        "GIT_EXTERNAL_DIFF",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
    ] {
        cmd.env_remove(var);
    }
    let mut child = cmd
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut bytes = Vec::new();
    stdout
        .by_ref()
        .take(MO_LIMIT_GIT_OUTPUT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MO_LIMIT_GIT_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = child.wait().ok()?;
    status.success().then_some(bytes)
}

fn materialize_git_head(new_path: &Path) -> Option<(TempDirGuard, PathBuf)> {
    let resolved_new = fs::canonicalize(new_path).ok()?;
    let dir_part = resolved_new.parent()?;
    let dir_str = dir_part.to_str()?;

    let top_bytes = run_git_capture(&["-C", dir_str, "rev-parse", "--show-toplevel"])?;
    let top_str = std::str::from_utf8(&top_bytes)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    if top_str.is_empty() {
        return None;
    }
    let top_path = fs::canonicalize(top_str).ok()?;
    let rel_path = resolved_new.strip_prefix(&top_path).ok()?;
    let rel_str = rel_path.to_str()?;
    let rel_posix = rel_str.replace('\\', "/");

    let head_spec = format!("HEAD:{rel_posix}");
    run_git_capture(&["-C", top_str, "cat-file", "-e", &head_spec])?;

    let list_bytes =
        run_git_capture(&["-C", top_str, "ls-tree", "-r", "-z", "--name-only", "HEAD"])?;

    let mut rnd = [0u8; 8];
    let _ = getrandom::fill(&mut rnd);
    let tmp_dir = std::env::temp_dir().join(format!("mo-diff-{:016x}", u64::from_le_bytes(rnd)));
    fs::create_dir_all(&tmp_dir).ok()?;
    let guard = TempDirGuard {
        path: tmp_dir.clone(),
    };

    for entry in list_bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(name) = std::str::from_utf8(entry) else {
            continue;
        };
        let is_mo = name.ends_with(".mo");
        let is_manifest = name == "mo.toml" || name.ends_with("/mo.toml");
        if !is_mo && !is_manifest {
            continue;
        }
        if name.starts_with('/') || name.split('/').any(|seg| seg == ".." || seg == ".") {
            continue;
        }
        let spec = format!("HEAD:{name}");
        let blob = run_git_capture(&["-C", top_str, "show", &spec])?;
        let dest = tmp_dir.join(name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).ok()?;
        }
        fs::write(&dest, &blob).ok()?;
    }

    let old_entry = tmp_dir.join(&rel_posix);
    Some((guard, old_entry))
}

pub(crate) struct Side {
    pub(crate) sources: SourceMap,
    pub(crate) diags: DiagBag,
    pub(crate) program: Option<CheckedProgram>,
    pub(crate) entry_service: Option<usize>,
    pub(crate) state_schema: [u8; 32],
    pub(crate) has_schema: bool,
    pub(crate) durable_schemas: BTreeMap<String, ([u8; 32], bool)>,
}

fn lib_mode_for(library: Option<&Path>) -> LibraryMode {
    match library {
        Some(dir) => LibraryMode::Directory(dir.to_path_buf()),
        None => LibraryMode::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        },
    }
}

fn populate_side_service_schemas(side: &mut Side) {
    let Some(prog) = side.program.as_ref() else {
        return;
    };
    side.entry_service = find_durable_actor(prog, None).ok();
    if prog.services.is_empty() {
        return;
    }
    let mut ldiags = DiagBag::new();
    let compiled_bc = lower_services(prog, Some(&side.sources), &mut ldiags)
        .filter(|_| !ldiags.has_any())
        .and_then(|lowered| {
            let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
            let wire = compile_services(&lowered.arena, &lowered.program, svcs, &mut ldiags)?;
            load_bytecode(&wire).ok()
        });
    for (svc_idx, svc) in prog.services.iter().enumerate() {
        let m = prog.modules.module(svc.module);
        if m.library || m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld.") {
            continue;
        }
        let aname = &prog.interfaces.symbol(svc.actor_symbol).name;
        let key = format!("{}.{aname}", m.name);
        let digest_opt = compiled_bc.as_ref().and_then(|bc| {
            let bc_svc = bc.services.get(svc_idx)?;
            let mut sbuf = Vec::new();
            write_schema(&bc.types, bc_svc.state_type, &mut sbuf)
                .ok()
                .map(|()| sha256_bytes(&sbuf))
        });
        match digest_opt {
            Some(digest) => {
                side.durable_schemas.insert(key, (digest, true));
                if side.entry_service == Some(svc_idx) {
                    side.state_schema = digest;
                    side.has_schema = true;
                }
            }
            None => {
                side.durable_schemas.insert(key, ([0u8; 32], false));
            }
        }
    }
}

fn load_side(path: &[u8], library: Option<&Path>) -> Side {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let opts = LoadOptions {
        library: lib_mode_for(library),
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };
    let set = load_program_bytes_with_black_box(&mut sources, path, &opts, &mut diags);
    let program = set
        .filter(|_| !diags.has_any())
        .and_then(|s| check_program(Some(&sources), s, &mut diags))
        .filter(|_| !diags.has_any());

    let mut side = Side {
        sources,
        diags,
        program,
        entry_service: None,
        state_schema: [0u8; 32],
        has_schema: false,
        durable_schemas: BTreeMap::new(),
    };
    populate_side_service_schemas(&mut side);
    side
}

fn load_side_with_upgrade_old(
    path: &[u8],
    old_s: &Side,
    migration: Option<&str>,
    library: Option<&Path>,
) -> Option<Side> {
    let old_p = old_s.program.as_ref()?;
    let mut bdiags = DiagBag::new();
    let (old_bundle, _) = mo_service::upgrade::bundle::bundle_from_loaded_program(
        &old_p.modules,
        &old_s.sources,
        false,
        false,
        &mut bdiags,
    )?;
    let mut new_raw_sources = SourceMap::new();
    let (new_bundle, _) = mo_service::upgrade::bundle::bundle_from_path_opts(
        path,
        library,
        true,
        false,
        migration,
        &mut bdiags,
        &mut new_raw_sources,
    )?;
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let checked = mo_service::upgrade::bundle::check_bundle_program_for(
        &new_bundle,
        Some(&old_bundle),
        migration,
        None,
        library,
        None,
        &mut diags,
        &mut sources,
    );
    if diags.has_any() || checked.is_none() {
        if diags.has_any() {
            return Some(Side {
                sources,
                diags,
                program: None,
                entry_service: None,
                state_schema: [0u8; 32],
                has_schema: false,
                durable_schemas: BTreeMap::new(),
            });
        }
        return None;
    }
    let checked = checked?;
    let mut side = Side {
        sources,
        diags,
        program: Some(checked.program),
        entry_service: None,
        state_schema: [0u8; 32],
        has_schema: false,
        durable_schemas: BTreeMap::new(),
    };
    populate_side_service_schemas(&mut side);
    Some(side)
}

fn format_type_norm(
    prog: &CheckedProgram,
    ty: TypeId,
    param_map: &mut BTreeMap<String, usize>,
    out: &mut String,
) {
    let t = prog.signatures.types.get(ty);
    match t.kind {
        SourceTypeKind::Parameter => {
            let next = param_map.len();
            let idx = *param_map.entry(t.name.clone()).or_insert(next);
            let _ = write!(out, "T{idx}");
        }
        SourceTypeKind::Named => {
            if let Some(mid) = t.module {
                let m = prog.modules.module(mid);
                if !m.library {
                    out.push_str(&m.name);
                    out.push('.');
                }
            }
            out.push_str(&t.name);
            if !t.arguments.is_empty() {
                out.push('(');
                for (i, &arg) in t.arguments.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    format_type_norm(prog, arg, param_map, out);
                }
                out.push(')');
            }
        }
        SourceTypeKind::Tuple => {
            out.push('(');
            for (i, &arg) in t.arguments.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_type_norm(prog, arg, param_map, out);
            }
            out.push(')');
        }
        SourceTypeKind::Function => {
            out.push_str("fn(");
            let params = t.arguments.len().saturating_sub(1);
            for (i, &arg) in t.arguments.iter().take(params).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_type_norm(prog, arg, param_map, out);
            }
            out.push_str(") : ");
            if let Some(&ret) = t.arguments.last() {
                format_type_norm(prog, ret, param_map, out);
            } else {
                out.push_str("Unit");
            }
        }
    }
}

fn format_actor_tool_sig(
    prog: &CheckedProgram,
    reply: ServiceReply,
    sig: &FunctionSignature,
    out: &mut String,
) {
    let rk = match reply {
        ServiceReply::ReadOnly => "read-only ",
        ServiceReply::Update => "update ",
        ServiceReply::ResultUpdate => "result-update ",
    };
    out.push_str(rk);
    let Some(ty_id) = sig.ty else {
        out.push_str("() : Unit");
        return;
    };
    let ft = prog.signatures.types.get(ty_id);
    let mut param_map = BTreeMap::new();
    out.push('(');
    let params = ft.arguments.len().saturating_sub(1);
    for (i, &arg) in ft.arguments.iter().take(params).skip(2).enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        format_type_norm(prog, arg, &mut param_map, out);
    }
    out.push_str(") : ");
    let Some(&ret) = ft.arguments.last() else {
        out.push_str("Unit");
        return;
    };
    let rt = prog.signatures.types.get(ret);
    match reply {
        ServiceReply::ReadOnly => format_type_norm(prog, ret, &mut param_map, out),
        ServiceReply::Update => {
            if rt.kind == SourceTypeKind::Tuple && rt.arguments.len() == 2 {
                format_type_norm(prog, rt.arguments[1], &mut param_map, out);
            } else {
                format_type_norm(prog, ret, &mut param_map, out);
            }
        }
        ServiceReply::ResultUpdate => {
            if rt.kind == SourceTypeKind::Named && rt.name == "Result" && rt.arguments.len() == 2 {
                let ok_t = prog.signatures.types.get(rt.arguments[0]);
                out.push_str("Result(");
                if ok_t.kind == SourceTypeKind::Tuple && ok_t.arguments.len() == 2 {
                    format_type_norm(prog, ok_t.arguments[1], &mut param_map, out);
                } else {
                    format_type_norm(prog, rt.arguments[0], &mut param_map, out);
                }
                out.push_str(", ");
                format_type_norm(prog, rt.arguments[1], &mut param_map, out);
                out.push(')');
            } else {
                format_type_norm(prog, ret, &mut param_map, out);
            }
        }
    }
}

fn format_type(prog: &CheckedProgram, ty: TypeId, out: &mut String) {
    let t = prog.signatures.types.get(ty);
    match t.kind {
        SourceTypeKind::Parameter => out.push_str(&t.name),
        SourceTypeKind::Named => {
            if let Some(mid) = t.module {
                let m = prog.modules.module(mid);
                if !m.library {
                    out.push_str(&m.name);
                    out.push('.');
                }
            }
            out.push_str(&t.name);
            if !t.arguments.is_empty() {
                out.push('(');
                for (i, &arg) in t.arguments.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    format_type(prog, arg, out);
                }
                out.push(')');
            }
        }
        SourceTypeKind::Tuple => {
            out.push('(');
            for (i, &arg) in t.arguments.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_type(prog, arg, out);
            }
            out.push(')');
        }
        SourceTypeKind::Function => {
            out.push_str("fn(");
            let params = t.arguments.len().saturating_sub(1);
            for (i, &arg) in t.arguments.iter().take(params).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_type(prog, arg, out);
            }
            out.push_str(") : ");
            if let Some(&ret) = t.arguments.last() {
                format_type(prog, ret, out);
            } else {
                out.push_str("Unit");
            }
        }
    }
}

fn format_function_sig(prog: &CheckedProgram, sig: &FunctionSignature, out: &mut String) {
    let Some(ty_id) = sig.ty else {
        out.push_str("() : Unit");
        return;
    };
    let ft = prog.signatures.types.get(ty_id);
    let mut param_map = BTreeMap::new();
    out.push('(');
    let params = ft.arguments.len().saturating_sub(1);
    for (i, &arg) in ft.arguments.iter().take(params).enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        format_type_norm(prog, arg, &mut param_map, out);
    }
    out.push_str(") : ");
    if let Some(&ret) = ft.arguments.last() {
        format_type_norm(prog, ret, &mut param_map, out);
    } else {
        out.push_str("Unit");
    }
    let ab_names = ["Equal", "Hash", "Order", "Text", "Number", "Json"];
    let mut norm_reqs = Vec::new();
    for (i, req) in sig.requirements.iter().enumerate() {
        if req.is_empty() {
            continue;
        }
        let tp_name = &prog.signatures.types.get(sig.type_parameters[i]).name;
        let next = param_map.len();
        let idx = *param_map.entry(tp_name.clone()).or_insert(next);
        norm_reqs.push((idx, req));
    }
    norm_reqs.sort_by_key(|(idx, _)| *idx);
    for (pos, (tp_idx, req)) in norm_reqs.into_iter().enumerate() {
        out.push_str(if pos > 0 { ", " } else { " where " });
        let _ = write!(out, "T{tp_idx}: ");
        let mut first = true;
        for (b, ab) in ab_names.iter().enumerate() {
            if (req.builtins & (1u8 << b)) != 0 {
                if !first {
                    out.push_str(" + ");
                }
                out.push_str(ab);
                first = false;
            }
        }
        let mut user_names: Vec<&str> = req
            .users
            .iter()
            .map(|&user_sym| prog.interfaces.symbol(user_sym).name.as_str())
            .collect();
        user_names.sort_unstable();
        for uname in user_names {
            if !first {
                out.push_str(" + ");
            }
            out.push_str(uname);
            first = false;
        }
    }
}

fn collect_caps_in_type(prog: &CheckedProgram, ty: TypeId, caps: &mut BTreeSet<String>) {
    let t = prog.signatures.types.get(ty);
    if t.kind == SourceTypeKind::Named && t.module.is_none() && is_capability_name(&t.name) {
        if !matches!(t.name.as_str(), "MonitorRef" | "ProcessId") {
            caps.insert(t.name.clone());
        }
        return;
    }
    if t.kind == SourceTypeKind::Named
        && let Some(m) = t.module
    {
        let qualified = format!("{}.{}", prog.modules.module(m).name, t.name);
        if is_capability_name(&qualified) {
            caps.insert(qualified);
            return;
        }
    }
    for &arg in &t.arguments {
        collect_caps_in_type(prog, arg, caps);
    }
}

fn collect_program_caps(prog: &CheckedProgram) -> Vec<String> {
    let mut caps = BTreeSet::new();
    if let Some(entry_fn) = prog.entry.function {
        let f = prog.function(entry_fn);
        for &bid in &prog.entry.capabilities {
            collect_caps_in_type(prog, f.body.binding(bid).ty, &mut caps);
        }
    }
    for f in &prog.functions {
        let sym = prog.interfaces.symbol(f.symbol);
        let m = prog.modules.module(sym.module);
        if !m.library
            && !m.is_black_box_test
            && sym.exported
            && let Some(ty) = prog.signatures.functions[f.signature.index()].ty
        {
            collect_caps_in_type(prog, ty, &mut caps);
        }
    }
    caps.into_iter().collect()
}

fn slice_source_span(sources: &SourceMap, span: Span) -> Option<&str> {
    let sf = sources.get(span.file)?;
    let bytes = sf.bytes().get(span.start as usize..span.end as usize)?;
    std::str::from_utf8(bytes).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AttenuationArg {
    Text(String),
    Int(i64),
    TextList(Vec<String>),
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AttenuationCall {
    pub(crate) native: String,
    pub(crate) args: Vec<AttenuationArg>,
    pub(crate) display: String,
}

fn decode_text_literal(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut hex = String::new();
                for h in chars.by_ref() {
                    if h == '}' {
                        break;
                    }
                    hex.push(h);
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

fn parse_int_literal(raw: &str) -> Option<i64> {
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    if let Some(neg) = cleaned.strip_prefix('-') {
        parse_unsigned_int_literal(neg).and_then(|v| v.checked_neg())
    } else {
        parse_unsigned_int_literal(&cleaned)
    }
}

fn parse_unsigned_int_literal(cleaned: &str) -> Option<i64> {
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        i64::from_str_radix(bin, 2).ok()
    } else {
        cleaned.parse::<i64>().ok()
    }
}

fn extract_attenuation_arg(
    sources: &SourceMap,
    tree: &SyntaxTree,
    body: &CheckedBody,
    expr_idx: mo_check::CheckedExprId,
) -> (AttenuationArg, String) {
    let e = body.expr(expr_idx);
    let node = tree.node(e.syntax);
    if node.kind == SyntaxKind::Text
        && let Some(raw) = slice_source_span(sources, node.span)
        && let Some(decoded) = decode_text_literal(raw)
    {
        return (AttenuationArg::Text(decoded), raw.to_string());
    }
    if node.kind == SyntaxKind::Int
        && let Some(raw) = slice_source_span(sources, node.span)
        && let Some(val) = parse_int_literal(raw)
    {
        return (AttenuationArg::Int(val), raw.to_string());
    }
    if node.kind == SyntaxKind::Negate
        && e.operands.len() == 1
        && tree.node(body.expr(e.operands[0]).syntax).kind == SyntaxKind::Int
        && let Some(raw) = slice_source_span(sources, node.span)
        && let Some(val) = parse_int_literal(raw)
    {
        return (AttenuationArg::Int(val), raw.to_string());
    }
    if node.kind == SyntaxKind::List {
        let mut items = Vec::with_capacity(e.operands.len());
        let mut out = String::from("[");
        let mut all_text = true;
        for (i, &op) in e.operands.iter().enumerate() {
            let item = body.expr(op);
            let inode = tree.node(item.syntax);
            if inode.kind != SyntaxKind::Text {
                all_text = false;
                break;
            }
            let Some(raw) = slice_source_span(sources, inode.span) else {
                all_text = false;
                break;
            };
            let Some(decoded) = decode_text_literal(raw) else {
                all_text = false;
                break;
            };
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(raw);
            items.push(decoded);
        }
        if all_text {
            out.push(']');
            return (AttenuationArg::TextList(items), out);
        }
    }
    (AttenuationArg::Dynamic, "<dynamic>".to_string())
}

fn scan_attenuations_body(
    sources: &SourceMap,
    tree: &SyntaxTree,
    body: &CheckedBody,
    out: &mut BTreeSet<AttenuationCall>,
) {
    for e in &body.items {
        let Some(ref native) = e.native else {
            continue;
        };
        let is_within = matches!(
            native.as_str(),
            "Files.within" | "ReadFiles.within" | "Command.within"
        );
        let is_ro = native == "Files.read_only";
        let is_hosts = matches!(
            native.as_str(),
            "Network.allow_hosts" | "Command.allow_programs"
        );
        let is_max_children = native == "Processes.max_children";
        let is_allow_bind = native == "HttpServer.allow_bind";
        if !is_within && !is_ro && !is_hosts && !is_max_children && !is_allow_bind {
            continue;
        }
        let mut args = Vec::new();
        let mut entry = format!("{native}(");
        if is_allow_bind && e.operands.len() >= 3 {
            let (a1, d1) = extract_attenuation_arg(sources, tree, body, e.operands[1]);
            let (a2, d2) = extract_attenuation_arg(sources, tree, body, e.operands[2]);
            entry.push_str(&d1);
            entry.push_str(", ");
            entry.push_str(&d2);
            args.push(a1);
            args.push(a2);
        } else if (is_within || is_hosts || is_max_children) && e.operands.len() >= 2 {
            let (a1, d1) = extract_attenuation_arg(sources, tree, body, e.operands[1]);
            entry.push_str(&d1);
            args.push(a1);
        }
        entry.push(')');
        out.insert(AttenuationCall {
            native: native.clone(),
            args,
            display: entry,
        });
    }
}

fn collect_attenuations(side: &Side, prog: &CheckedProgram) -> Vec<AttenuationCall> {
    let mut set = BTreeSet::new();
    for f in &prog.functions {
        let sym = prog.interfaces.symbol(f.symbol);
        let m = prog.modules.module(sym.module);
        if !m.library && !m.is_black_box_test {
            scan_attenuations_body(&side.sources, &m.syntax.tree, &f.body, &mut set);
        }
    }
    for c in &prog.constants {
        let sym = prog.interfaces.symbol(c.symbol);
        let m = prog.modules.module(sym.module);
        if !m.library && !m.is_black_box_test {
            scan_attenuations_body(&side.sources, &m.syntax.tree, &c.initializer, &mut set);
        }
    }
    set.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PubItem {
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    pub(crate) sig: String,
}

fn collect_public_surface(side: &Side, prog: &CheckedProgram) -> Vec<PubItem> {
    let mut items = Vec::new();
    for (midx, m) in prog.modules.modules.iter().enumerate() {
        if m.library
            || m.is_black_box_test
            || m.name == "UpgradeOld"
            || m.name.starts_with("UpgradeOld.")
        {
            continue;
        }
        let mid = ModuleId(midx as u32);
        let scope = prog.interfaces.scope(mid);
        for (sidx, sym) in scope.symbols.iter().enumerate() {
            if !sym.exported {
                continue;
            }
            let sym_ref = SymRef::new(mid, mo_check::SymIdx(sidx as u32));
            if sym.decl_kind == SyntaxKind::Actor {
                let name = format!("{}.{}", m.name, sym.name);
                items.push(PubItem {
                    kind: "actor",
                    name: name.clone(),
                    sig: "actor".to_string(),
                });
                for asvc in &prog.services {
                    if asvc.actor_symbol != sym_ref {
                        continue;
                    }
                    for tl in &asvc.tools {
                        let fn_def = prog.function(tl.function);
                        let tsym = prog.interfaces.symbol(fn_def.symbol);
                        let mut call_sig = String::new();
                        format_actor_tool_sig(
                            prog,
                            tl.reply,
                            &prog.signatures.functions[fn_def.signature.index()],
                            &mut call_sig,
                        );
                        items.push(PubItem {
                            kind: "actor_call",
                            name: format!("{name}.{}", tsym.name),
                            sig: call_sig,
                        });
                    }
                }
                continue;
            }
            if sym.decl_kind == SyntaxKind::Ability {
                let name = format!("{}.{}", m.name, sym.name);
                let mut sig = String::from("ability");
                if let Some(ab) = prog
                    .signatures
                    .abilities
                    .iter()
                    .find(|a| a.symbol == sym_ref)
                {
                    let mut pmap = BTreeMap::new();
                    for method in &ab.methods {
                        let _ = write!(sig, " fn {}(", method.name);
                        for (pi, &pty) in method.params.iter().enumerate() {
                            if pi > 0 {
                                sig.push_str(", ");
                            }
                            format_type_norm(prog, pty, &mut pmap, &mut sig);
                        }
                        sig.push_str(") : ");
                        format_type_norm(prog, method.ret_ty, &mut pmap, &mut sig);
                    }
                }
                items.push(PubItem {
                    kind: "ability",
                    name,
                    sig,
                });
                continue;
            }
            if !matches!(sym.decl_kind, SyntaxKind::Struct | SyntaxKind::Enum) {
                continue;
            }
            let name = format!("{}.{}", m.name, sym.name);
            let arity = prog
                .signatures
                .data_signature_by_symbol(sym_ref)
                .map(|(_, ds)| prog.signatures.types.get(ds.ty).arguments.len())
                .unwrap_or_else(|| {
                    prog.signatures
                        .data
                        .iter()
                        .find(|ds| {
                            let dsym = prog.interfaces.symbol(ds.symbol);
                            ds.symbol.module == mid
                                && dsym.owner == Some(mo_check::SymIdx(sidx as u32))
                        })
                        .map_or(0, |ds| prog.signatures.types.get(ds.ty).arguments.len())
                });
            let mut sig = format!(
                "{} {}",
                if sym.insides { "open" } else { "opaque" },
                if sym.decl_kind == SyntaxKind::Struct {
                    "struct"
                } else {
                    "enum"
                }
            );
            if arity > 0 {
                let _ = write!(sig, "[arity={arity}]");
            }
            if sym.insides {
                let mut pmap = BTreeMap::new();
                for ds in &prog.signatures.data {
                    let ds_sym = prog.interfaces.symbol(ds.symbol);
                    let belongs = ds.symbol == sym_ref
                        || (ds.symbol.module == mid
                            && ds_sym.owner == Some(mo_check::SymIdx(sidx as u32)));
                    if belongs {
                        let _ = write!(sig, " {}(", ds_sym.name);
                        for (fi, &fidx) in ds.by_index.iter().enumerate() {
                            if fi > 0 {
                                sig.push_str(", ");
                            }
                            let fl = &ds.fields[fidx];
                            if let Some(ref fname) = fl.name {
                                sig.push_str(fname);
                                sig.push_str(": ");
                            }
                            format_type_norm(prog, fl.ty, &mut pmap, &mut sig);
                        }
                        sig.push(')');
                    }
                }
            }
            items.push(PubItem {
                kind: "type",
                name,
                sig,
            });
        }
    }

    for (fidx, f) in prog.functions.iter().enumerate() {
        let sym = prog.interfaces.symbol(f.symbol);
        let m = prog.modules.module(sym.module);
        if m.library
            || m.is_black_box_test
            || m.name == "UpgradeOld"
            || m.name.starts_with("UpgradeOld.")
            || !sym.exported
        {
            continue;
        }
        let mut name = String::new();
        append_function_name(&mut name, prog, CheckedFuncId(fidx as u32));
        let fsig = &prog.signatures.functions[f.signature.index()];
        let mut sig = String::new();
        if !fsig.type_parameters.is_empty() {
            let _ = write!(sig, "[arity={}] ", fsig.type_parameters.len());
        }
        format_function_sig(prog, fsig, &mut sig);
        items.push(PubItem {
            kind: "function",
            name,
            sig,
        });
    }

    for c in &prog.constants {
        let sym = prog.interfaces.symbol(c.symbol);
        let m = prog.modules.module(sym.module);
        if m.library
            || m.is_black_box_test
            || m.name == "UpgradeOld"
            || m.name.starts_with("UpgradeOld.")
            || !sym.exported
        {
            continue;
        }
        let name = format!("{}.{}", m.name, sym.name);
        let mut sig = String::new();
        format_type(prog, c.ty, &mut sig);
        items.push(PubItem {
            kind: "constant",
            name,
            sig,
        });
    }

    if let Some(svc_idx) = side.entry_service {
        let svc = &prog.services[svc_idx];
        let m = prog.modules.module(svc.module);
        for tl in &svc.tools {
            let fn_def = prog.function(tl.function);
            let tsym = prog.interfaces.symbol(fn_def.symbol);
            let mut sig = String::new();
            format_actor_tool_sig(
                prog,
                tl.reply,
                &prog.signatures.functions[fn_def.signature.index()],
                &mut sig,
            );
            items.push(PubItem {
                kind: "tool",
                name: format!("service.tool.{}", tsym.name),
                sig,
            });
        }
        for tm in &svc.timers {
            let fn_def = prog.function(tm.function);
            let tsym = prog.interfaces.symbol(fn_def.symbol);
            let iv_text = m
                .syntax
                .tree
                .node(tm.syntax)
                .children
                .first()
                .and_then(|c| *c)
                .and_then(|id| slice_source_span(&side.sources, m.syntax.tree.node(id).span))
                .unwrap_or("");
            items.push(PubItem {
                kind: "timer",
                name: format!("service.timer.{}", tsym.name),
                sig: format!("every {iv_text}"),
            });
        }
    }

    items.sort();
    items
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContractOutcome {
    Passed,
    Failed,
    SignatureChanged,
    Removed,
}

impl ContractOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::SignatureChanged => "signature_changed",
            Self::Removed => "removed",
        }
    }
}

pub(crate) struct ContractItem {
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    is_service: bool,
    old_spec_idx: usize,
    old_svc_promise_idx: usize,
    old_module: ModuleId,
    new_module: Option<ModuleId>,
    new_fn_idx: Option<CheckedFuncId>,
    pub(crate) outcome: ContractOutcome,
    spliced_prefix: String,
}

fn fn_body_start(tree: &SyntaxTree, fn_node: NodeId) -> u32 {
    let node = tree.node(fn_node);
    let mut at = node.span.start;
    for i in 0..5 {
        if let Some(child_id) = node.children.get(i).copied().flatten() {
            let part = tree.node(child_id);
            if i == 4 && part.kind == SyntaxKind::Sequence {
                for &sub_id in part.children.iter().flatten() {
                    at = at.max(tree.node(sub_id).span.end);
                }
            } else {
                at = at.max(part.span.end);
            }
        }
    }
    at
}

fn expr_ident_span(tree: &SyntaxTree, node_id: NodeId) -> Option<Span> {
    let syn = tree.node(node_id);
    if syn.kind == SyntaxKind::Name {
        return Some(syn.span);
    }
    if syn.kind == SyntaxKind::FieldAccess
        && let Some(first) = syn.children.first().copied().flatten()
    {
        return Some(tree.node(first).span);
    }
    if syn.kind == SyntaxKind::Postfix
        && let Some(last_id) = syn.children.last().copied().flatten()
    {
        let last = tree.node(last_id);
        if last.kind == SyntaxKind::FieldAccess
            && let Some(first) = last.children.first().copied().flatten()
        {
            return Some(tree.node(first).span);
        }
    }
    None
}

struct HelperMap {
    fn_alias: Vec<Option<String>>,
    const_alias: Vec<Option<String>>,
    need_fn: Vec<bool>,
    need_const: Vec<bool>,
    alias_edits: HashMap<u32, Vec<(Span, String)>>,
}

fn contract_alias_edits(
    old: &CheckedProgram,
    new: &CheckedProgram,
) -> HashMap<u32, Vec<(Span, String)>> {
    let mut edits = HashMap::new();
    for module in old.modules.modules.iter().filter(|m| !m.library) {
        let Some(next) = new.modules.find_by_name(&module.name) else {
            continue;
        };
        let old_scope = old.interfaces.scope(module.id);
        let new_scope = new.interfaces.scope(next);
        let mut renames = HashMap::new();
        for alias in &old_scope.aliases {
            let name = &old.modules.module(alias.module).name;
            let Some(target) = new.modules.find_by_name(name) else {
                continue;
            };
            if new_scope
                .find_alias(alias.name.as_bytes())
                .is_some_and(|a| a.module == target)
            {
                continue;
            }
            if let Some(other) = new_scope.aliases.iter().find(|a| a.module == target) {
                renames.insert(alias.name.as_bytes(), other.name.as_str());
            }
        }
        if renames.is_empty() {
            continue;
        }
        let tree = &module.syntax.tree;
        let mut replacements = Vec::new();
        for index in 0..tree.node_count() {
            let node = tree.node(NodeId(index as u32));
            let is_access = matches!(node.kind, SyntaxKind::Qualified | SyntaxKind::FieldAccess)
                || (node.kind == SyntaxKind::Postfix
                    && node.children.get(1).copied().flatten().is_some_and(|step| {
                        matches!(
                            tree.node(step).kind,
                            SyntaxKind::Qualified | SyntaxKind::FieldAccess
                        )
                    }));
            if is_access
                && node.children.len() >= 2
                && let Some(prefix) = node.children[0]
                && tree.node(prefix).kind == SyntaxKind::CapName
                && let Some(replacement) = tree.node_text(prefix).and_then(|key| renames.get(key))
            {
                replacements.push((tree.node(prefix).span, (*replacement).to_string()));
            }
        }
        edits.insert(module.file, replacements);
    }
    edits
}

fn mark_helpers_in_body(
    old_p: &CheckedProgram,
    body: &CheckedBody,
    module: ModuleId,
    subject_fn: Option<CheckedFuncId>,
    hm: &mut HelperMap,
    wf: &mut Vec<usize>,
    wc: &mut Vec<usize>,
) {
    for item in &body.items {
        let Some(sym) = item.symbol else {
            continue;
        };
        if sym.module != module {
            continue;
        }
        if let Some(fidx) = old_p.functions.iter().position(|f| f.symbol == sym) {
            if subject_fn.map(CheckedFuncId::index) != Some(fidx) && !hm.need_fn[fidx] {
                hm.need_fn[fidx] = true;
                wf.push(fidx);
            }
            continue;
        }
        if let Some(cidx) = old_p.constants.iter().position(|c| c.symbol == sym)
            && !hm.need_const[cidx]
        {
            hm.need_const[cidx] = true;
            wc.push(cidx);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "source rewriting needs old side, tree, checked body, range, subject, helper map, and old/new functions"
)]
fn append_rewritten_range(
    old_s: &Side,
    old_p: &CheckedProgram,
    tree: &SyntaxTree,
    body: &CheckedBody,
    file: u32,
    range_start: u32,
    range_end: u32,
    subject_fn: Option<CheckedFuncId>,
    hm: &HelperMap,
    old_fn: Option<&CheckedFunction>,
    new_fn: Option<&CheckedFunction>,
    out: &mut Vec<u8>,
) {
    let mut edits: Vec<(u32, u32, String)> = Vec::new();
    if let Some(aliases) = hm.alias_edits.get(&file) {
        edits.extend(
            aliases
                .iter()
                .filter(|(s, _)| s.start >= range_start && s.end <= range_end)
                .map(|(s, name)| (s.start, s.end, name.clone())),
        );
    }
    for e in &body.items {
        let Some(sp) = expr_ident_span(tree, e.syntax) else {
            continue;
        };
        if sp.file != file || sp.start < range_start || sp.end > range_end {
            continue;
        }
        let mut rep: Option<String> = None;
        if let Some(sym) = e.symbol {
            for (fidx, f) in old_p.functions.iter().enumerate() {
                if subject_fn.map(CheckedFuncId::index) != Some(fidx)
                    && f.symbol == sym
                    && hm.need_fn[fidx]
                {
                    rep = hm.fn_alias[fidx].clone();
                    break;
                }
            }
            if rep.is_none() {
                for (cidx, c) in old_p.constants.iter().enumerate() {
                    if c.symbol == sym && hm.need_const[cidx] {
                        rep = hm.const_alias[cidx].clone();
                        break;
                    }
                }
            }
        } else if let (Some(bid), Some(ofn), Some(nfn)) = (e.binding, old_fn, new_fn) {
            for (p, &obid) in ofn.parameters.iter().enumerate() {
                if obid == bid
                    && let Some(&nbid) = nfn.parameters.get(p)
                {
                    let oname = &ofn.body.binding(obid).name;
                    let nname = &nfn.body.binding(nbid).name;
                    if oname != nname {
                        rep = Some(nname.clone());
                    }
                    break;
                }
            }
        }
        if let Some(r) = rep {
            edits.push((sp.start, sp.end, r));
        }
    }
    edits.sort_by_key(|e| e.0);
    let Some(sf) = old_s.sources.get(file) else {
        return;
    };
    let bytes = sf.bytes();
    let mut at = range_start;
    for (start, end, rep) in edits {
        if start < at {
            continue;
        }
        out.extend_from_slice(&bytes[at as usize..start as usize]);
        out.extend_from_slice(rep.as_bytes());
        at = end;
    }
    out.extend_from_slice(&bytes[at as usize..range_end as usize]);
}

fn try_run_contracts(
    opts: &DiffOptions<'_>,
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
    items: &mut [ContractItem],
    active: &[bool],
) -> bool {
    let mut hm = HelperMap {
        fn_alias: vec![None; old_p.functions.len()],
        const_alias: vec![None; old_p.constants.len()],
        need_fn: vec![false; old_p.functions.len()],
        need_const: vec![false; old_p.constants.len()],
        alias_edits: contract_alias_edits(old_p, new_p),
    };

    for (k, item) in items.iter().enumerate() {
        if !active[k] {
            continue;
        }
        let mut wf = Vec::new();
        let mut wc = Vec::new();
        let (body, subj) = if item.is_service {
            let Some(esvc) = old_s.entry_service else {
                continue;
            };
            (
                &old_p.services[esvc].promises[item.old_svc_promise_idx]
                    .spec
                    .body,
                None,
            )
        } else {
            let sp = &old_p.specs[item.old_spec_idx];
            (&sp.body, sp.subject)
        };
        mark_helpers_in_body(
            old_p,
            body,
            item.old_module,
            subj,
            &mut hm,
            &mut wf,
            &mut wc,
        );
        let (mut fi, mut ci) = (0usize, 0usize);
        while fi < wf.len() || ci < wc.len() {
            while fi < wf.len() {
                let f = wf[fi];
                fi += 1;
                mark_helpers_in_body(
                    old_p,
                    &old_p.functions[f].body,
                    item.old_module,
                    subj,
                    &mut hm,
                    &mut wf,
                    &mut wc,
                );
            }
            while ci < wc.len() {
                let c = wc[ci];
                ci += 1;
                mark_helpers_in_body(
                    old_p,
                    &old_p.constants[c].initializer,
                    item.old_module,
                    subj,
                    &mut hm,
                    &mut wf,
                    &mut wc,
                );
            }
        }
    }

    for (f, func) in old_p.functions.iter().enumerate() {
        if hm.need_fn[f] {
            let orig = &old_p.interfaces.symbol(func.symbol).name;
            let suffix = if orig.ends_with('?') { "?" } else { "" };
            hm.fn_alias[f] = Some(format!("mo_diff_old_fn_{f}{suffix}"));
        }
    }
    for (c, need) in hm.need_const.iter().enumerate() {
        if *need {
            hm.const_alias[c] = Some(format!("mo_diff_old_const_{c}"));
        }
    }

    let mut added_fn_promises = vec![0u32; new_p.functions.len()];
    let mut added_fn_examples = vec![0u32; new_p.functions.len()];
    let mut added_svc_promises = 0u32;

    let mut synth_sources = SourceMap::new();
    for (midx, nm) in new_p.modules.modules.iter().enumerate() {
        if nm.library {
            continue;
        }
        let mid = ModuleId(midx as u32);
        let Some(nsrc) = new_s.sources.get(nm.syntax.span.file) else {
            return false;
        };
        let nbytes = nsrc.bytes();
        let mut inserts: Vec<(u32, Vec<u8>)> = Vec::new();

        for (k, item) in items.iter_mut().enumerate() {
            if !active[k] || item.new_module != Some(mid) {
                continue;
            }
            let om_tree = &old_p.modules.module(item.old_module).syntax.tree;
            if item.is_service {
                let (Some(old_esvc), Some(new_esvc)) = (old_s.entry_service, new_s.entry_service)
                else {
                    continue;
                };
                let old_svc = &old_p.services[old_esvc];
                let new_svc = &new_p.services[new_esvc];
                let sp = &old_svc.promises[item.old_svc_promise_idx];
                let mut snippet = Vec::new();
                snippet.extend_from_slice(b"\n  promise \"contract\"");
                if let Some(tidx) = sp.tool {
                    let tname = &old_p
                        .interfaces
                        .symbol(old_p.function(old_svc.tools[tidx as usize].function).symbol)
                        .name;
                    snippet.extend_from_slice(b" on ");
                    snippet.extend_from_slice(tname.as_bytes());
                }
                snippet.push(b'\n');
                for cond in &sp.spec.conditions {
                    let cs = cond.text.span;
                    snippet.extend_from_slice(b"    ");
                    append_rewritten_range(
                        old_s,
                        old_p,
                        om_tree,
                        &sp.spec.body,
                        cs.file,
                        cs.start,
                        cs.end,
                        None,
                        &hm,
                        None,
                        None,
                        &mut snippet,
                    );
                    snippet.push(b'\n');
                }
                snippet.extend_from_slice(b"  end\n");
                added_svc_promises += 1;
                let ord = new_svc.promises.len() as u32 + added_svc_promises;
                item.spliced_prefix = format!("{}.service.promise.{ord}", nm.name);
                let svc_end = nm.syntax.tree.node(new_svc.syntax).span.end;
                inserts.push((svc_end.saturating_sub(3), snippet));
            } else {
                let Some(new_fn_id) = item.new_fn_idx else {
                    continue;
                };
                let sp = &old_p.specs[item.old_spec_idx];
                let Some(old_subj_id) = sp.subject else {
                    continue;
                };
                let old_fn = old_p.function(old_subj_id);
                let new_fn = new_p.function(new_fn_id);
                let new_decl = new_p.interfaces.symbol(new_fn.symbol).declaration;
                let insert_at = fn_body_start(&nm.syntax.tree, new_decl);
                let existing = new_p
                    .specs
                    .iter()
                    .filter(|s| s.subject == Some(new_fn_id) && s.kind == sp.kind)
                    .count() as u32;
                let mut snippet = Vec::new();
                let mut name_buf = String::new();
                append_function_name(&mut name_buf, new_p, new_fn_id);
                if sp.kind == CheckedSpecKind::Promise {
                    snippet.extend_from_slice(b"\n  promise \"contract\"\n");
                    for cond in &sp.conditions {
                        let cs = cond.text.span;
                        snippet.extend_from_slice(b"    ");
                        append_rewritten_range(
                            old_s,
                            old_p,
                            om_tree,
                            &sp.body,
                            cs.file,
                            cs.start,
                            cs.end,
                            Some(old_subj_id),
                            &hm,
                            Some(old_fn),
                            Some(new_fn),
                            &mut snippet,
                        );
                        snippet.push(b'\n');
                    }
                    snippet.extend_from_slice(b"  end\n");
                    added_fn_promises[new_fn_id.index()] += 1;
                    let ord = existing + added_fn_promises[new_fn_id.index()];
                    let _ = write!(name_buf, ".promise.{ord}");
                } else {
                    let es = sp.text.span;
                    snippet.extend_from_slice(b"\n  examples\n    ");
                    append_rewritten_range(
                        old_s,
                        old_p,
                        om_tree,
                        &sp.body,
                        es.file,
                        es.start,
                        es.end,
                        Some(old_subj_id),
                        &hm,
                        Some(old_fn),
                        Some(new_fn),
                        &mut snippet,
                    );
                    snippet.extend_from_slice(b"\n  end\n");
                    added_fn_examples[new_fn_id.index()] += 1;
                    let ord = existing + added_fn_examples[new_fn_id.index()];
                    let _ = write!(name_buf, ".example.{ord}");
                }
                item.spliced_prefix = name_buf;
                inserts.push((insert_at, snippet));
            }
        }

        if let Some(old_m_idx) = old_p
            .modules
            .modules
            .iter()
            .position(|om| !om.library && om.name == nm.name)
        {
            let old_mid = ModuleId(old_m_idx as u32);
            let om_tree = &old_p.modules.module(old_mid).syntax.tree;
            for (cidx, c) in old_p.constants.iter().enumerate() {
                if !hm.need_const[cidx] || c.symbol.module != old_mid {
                    continue;
                }
                let Some(ref alias) = hm.const_alias[cidx] else {
                    continue;
                };
                let decl = om_tree.node(old_p.interfaces.symbol(c.symbol).declaration);
                let Some(rhs_id) = decl.children.get(1).copied().flatten() else {
                    continue;
                };
                let rhs = om_tree.node(rhs_id);
                let mut snippet = Vec::new();
                snippet.push(b'\n');
                snippet.extend_from_slice(alias.as_bytes());
                snippet.extend_from_slice(b" = ");
                append_rewritten_range(
                    old_s,
                    old_p,
                    om_tree,
                    &c.initializer,
                    rhs.span.file,
                    rhs.span.start,
                    rhs.span.end,
                    None,
                    &hm,
                    None,
                    None,
                    &mut snippet,
                );
                snippet.push(b'\n');
                inserts.push((nbytes.len() as u32, snippet));
            }
            for (fidx, f) in old_p.functions.iter().enumerate() {
                if !hm.need_fn[fidx] || f.symbol.module != old_mid {
                    continue;
                }
                let Some(ref alias) = hm.fn_alias[fidx] else {
                    continue;
                };
                let decl_id = old_p.interfaces.symbol(f.symbol).declaration;
                let decl = om_tree.node(decl_id);
                let Some(name_id) = decl.children.first().copied().flatten() else {
                    continue;
                };
                let name_syn = om_tree.node(name_id);
                let bstart = fn_body_start(om_tree, decl_id);
                let header_end = decl
                    .children
                    .get(4)
                    .copied()
                    .flatten()
                    .and_then(|seq_id| om_tree.node(seq_id).children.first().copied().flatten())
                    .map_or(bstart, |first_id| om_tree.node(first_id).span.start);
                let mut snippet = Vec::new();
                snippet.extend_from_slice(b"\nfn ");
                snippet.extend_from_slice(alias.as_bytes());
                append_rewritten_range(
                    old_s,
                    old_p,
                    om_tree,
                    &f.body,
                    decl.span.file,
                    name_syn.span.end,
                    header_end,
                    None,
                    &hm,
                    None,
                    None,
                    &mut snippet,
                );
                snippet.push(b'\n');
                append_rewritten_range(
                    old_s,
                    old_p,
                    om_tree,
                    &f.body,
                    decl.span.file,
                    bstart,
                    decl.span.end,
                    None,
                    &hm,
                    None,
                    None,
                    &mut snippet,
                );
                snippet.push(b'\n');
                inserts.push((nbytes.len() as u32, snippet));
            }
        }

        inserts.sort_by_key(|ins| ins.0);
        let mut file_buf = Vec::with_capacity(nbytes.len() + 1024);
        let mut at = 0usize;
        for (off, bytes) in inserts {
            let off = off as usize;
            if off >= at && off <= nbytes.len() {
                file_buf.extend_from_slice(&nbytes[at..off]);
                file_buf.extend_from_slice(&bytes);
                at = off;
            }
        }
        file_buf.extend_from_slice(&nbytes[at..]);
        let _ = synth_sources.add_bytes(nsrc.path_lossy().as_bytes().to_vec(), file_buf);
    }

    let mut synth_diags = DiagBag::new();
    let load_opts = LoadOptions {
        library: lib_mode_for(opts.library),
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };
    let Some(set) = load_bundle_with_template(
        &mut synth_sources,
        Some(&new_p.modules),
        &load_opts,
        &mut synth_diags,
    )
    .filter(|_| !synth_diags.has_any()) else {
        return false;
    };
    let Some(prog) = check_program(Some(&synth_sources), set, &mut synth_diags)
        .filter(|_| !synth_diags.has_any())
    else {
        return false;
    };

    let cfg = TestConfig {
        calls: 200,
        seconds: 2,
        sequences: 200,
        gated: true,
        ..TestConfig::default()
    };
    let Some(mut sel) = select_tests(&prog, &cfg, &mut synth_diags) else {
        return false;
    };
    if sel.mistake.is_some() || synth_diags.has_any() {
        return false;
    }
    sel.items.retain(|obs| {
        items
            .iter()
            .enumerate()
            .any(|(k, item)| active[k] && obs.name == item.spliced_prefix)
    });

    let mut quiet = std::io::sink();
    let mut totals = TestTotals::default();
    let mut gated = GatedRun {
        checks: Vec::new(),
        use_planned_checks: false,
        record: false,
        shrink: true,
        stop: false,
        limit: u64::MAX,
        start_limit: u64::MAX,
        started: false,
        start_steps: 0,
        start_entered: Vec::new(),
        ran: 0,
    };
    run_gated(
        &cfg,
        &prog,
        &synth_sources,
        &sel,
        &mut quiet,
        &mut synth_diags,
        &mut totals,
        &mut gated,
    );

    for (k, item) in items.iter_mut().enumerate() {
        if !active[k] {
            continue;
        }
        let mut saw_any = false;
        let mut all_passed = true;
        for chk in &gated.checks {
            let gn = chk.name.as_str();
            let mut same = gn == item.spliced_prefix;
            if !same
                && let Some(pos) = gn.find("::")
                && let Some(dot_pos) = item.spliced_prefix.find(".promise.")
            {
                let tail = &gn[pos + 2..];
                let fn_prefix = &item.spliced_prefix[..dot_pos];
                let dot_suffix = &item.spliced_prefix[dot_pos..];
                same = tail.starts_with(fn_prefix)
                    && tail.as_bytes().get(fn_prefix.len()) == Some(&b'(')
                    && tail[fn_prefix.len()..].contains(dot_suffix);
            }
            if same {
                saw_any = true;
                if chk.outcome != CheckOutcome::Passed {
                    all_passed = false;
                }
            }
        }
        item.outcome = if saw_any && all_passed {
            ContractOutcome::Passed
        } else {
            ContractOutcome::Failed
        };
    }

    true
}

fn evaluate_contracts(
    opts: &DiffOptions<'_>,
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
) -> Vec<ContractItem> {
    let mut items = Vec::new();
    let mut active = Vec::new();
    let mut fn_prom_ord = vec![0u32; old_p.functions.len()];
    let mut fn_ex_ord = vec![0u32; old_p.functions.len()];

    for (i, sp) in old_p.specs.iter().enumerate() {
        if old_p.modules.module(sp.module).library
            || !matches!(sp.kind, CheckedSpecKind::Promise | CheckedSpecKind::Example)
        {
            continue;
        }
        let Some(subj_id) = sp.subject else {
            continue;
        };
        let ord = if sp.kind == CheckedSpecKind::Promise {
            fn_prom_ord[subj_id.index()] += 1;
            fn_prom_ord[subj_id.index()]
        } else {
            fn_ex_ord[subj_id.index()] += 1;
            fn_ex_ord[subj_id.index()]
        };
        let mut cname = String::new();
        append_function_name(&mut cname, old_p, subj_id);
        let _ = write!(
            cname,
            "{}{ord}",
            if sp.kind == CheckedSpecKind::Promise {
                ".promise."
            } else {
                ".example."
            }
        );

        let old_fn = old_p.function(subj_id);
        let old_fn_name = &old_p.interfaces.symbol(old_fn.symbol).name;
        let mod_name = &old_p.modules.module(sp.module).name;
        let new_mod = new_p
            .modules
            .modules
            .iter()
            .position(|m| !m.library && m.name == *mod_name)
            .map(|idx| ModuleId(idx as u32));

        let mut outcome = ContractOutcome::Removed;
        let mut matched_fn = None;
        if let Some(nmid) = new_mod {
            let mut osig = String::new();
            format_function_sig(
                old_p,
                &old_p.signatures.functions[old_fn.signature.index()],
                &mut osig,
            );
            let mut any_same_name = false;
            for (nf_idx, nf) in new_p.functions.iter().enumerate() {
                let nsym = new_p.interfaces.symbol(nf.symbol);
                if nsym.module != nmid || nsym.name != *old_fn_name {
                    continue;
                }
                any_same_name = true;
                let mut nsig = String::new();
                format_function_sig(
                    new_p,
                    &new_p.signatures.functions[nf.signature.index()],
                    &mut nsig,
                );
                if osig == nsig {
                    matched_fn = Some(CheckedFuncId(nf_idx as u32));
                }
            }
            if matched_fn.is_some() {
                outcome = ContractOutcome::Passed;
            } else if any_same_name {
                outcome = ContractOutcome::SignatureChanged;
            }
        }

        items.push(ContractItem {
            name: cname,
            kind: if sp.kind == CheckedSpecKind::Promise {
                "promise"
            } else {
                "example"
            },
            is_service: false,
            old_spec_idx: i,
            old_svc_promise_idx: 0,
            old_module: sp.module,
            new_module: new_mod,
            new_fn_idx: matched_fn,
            outcome,
            spliced_prefix: String::new(),
        });
        active.push(matched_fn.is_some());
    }

    if let Some(old_esvc) = old_s.entry_service {
        let old_svc = &old_p.services[old_esvc];
        let old_mod_name = &old_p.modules.module(old_svc.module).name;
        for (j, sp) in old_svc.promises.iter().enumerate() {
            let cname = format!("{old_mod_name}.service.promise.{}", j + 1);
            let mut outcome = ContractOutcome::Removed;
            if let Some(new_esvc) = new_s.entry_service {
                let new_svc = &new_p.services[new_esvc];
                let state_same = old_s.has_schema
                    && new_s.has_schema
                    && old_s.state_schema == new_s.state_schema;
                match sp.tool {
                    None => {
                        outcome = if state_same {
                            ContractOutcome::Passed
                        } else {
                            ContractOutcome::SignatureChanged
                        };
                    }
                    Some(tidx) => {
                        let tname = &old_p
                            .interfaces
                            .symbol(old_p.function(old_svc.tools[tidx as usize].function).symbol)
                            .name;
                        let new_t = new_svc.tools.iter().position(|nt| {
                            new_p
                                .interfaces
                                .symbol(new_p.function(nt.function).symbol)
                                .name
                                == *tname
                        });
                        match new_t {
                            None => outcome = ContractOutcome::Removed,
                            Some(nt_idx) => {
                                if !state_same
                                    || old_svc.tools[tidx as usize].reply
                                        != new_svc.tools[nt_idx].reply
                                {
                                    outcome = ContractOutcome::SignatureChanged;
                                } else {
                                    let ofn = old_p.function(old_svc.tools[tidx as usize].function);
                                    let nfn = new_p.function(new_svc.tools[nt_idx].function);
                                    let mut osig = String::new();
                                    let mut nsig = String::new();
                                    format_function_sig(
                                        old_p,
                                        &old_p.signatures.functions[ofn.signature.index()],
                                        &mut osig,
                                    );
                                    format_function_sig(
                                        new_p,
                                        &new_p.signatures.functions[nfn.signature.index()],
                                        &mut nsig,
                                    );
                                    let mut params_same = ofn.parameters.len()
                                        == nfn.parameters.len()
                                        && osig == nsig;
                                    for p in 2..ofn.parameters.len() {
                                        if !params_same {
                                            break;
                                        }
                                        params_same = ofn.body.binding(ofn.parameters[p]).name
                                            == nfn.body.binding(nfn.parameters[p]).name;
                                    }
                                    outcome = if params_same {
                                        ContractOutcome::Passed
                                    } else {
                                        ContractOutcome::SignatureChanged
                                    };
                                }
                            }
                        }
                    }
                }
            }
            items.push(ContractItem {
                name: cname,
                kind: "service_promise",
                is_service: true,
                old_spec_idx: 0,
                old_svc_promise_idx: j,
                old_module: ModuleId(0),
                new_module: Some(ModuleId(0)),
                new_fn_idx: None,
                outcome,
                spliced_prefix: String::new(),
            });
            active.push(outcome == ContractOutcome::Passed);
        }
    }

    if active.iter().any(|&a| a)
        && !try_run_contracts(opts, old_s, old_p, new_s, new_p, &mut items, &active)
    {
        for k in 0..items.len() {
            if !active[k] {
                continue;
            }
            let mut single = vec![false; items.len()];
            single[k] = true;
            if !try_run_contracts(opts, old_s, old_p, new_s, new_p, &mut items, &single) {
                items[k].outcome = ContractOutcome::SignatureChanged;
            }
        }
    }

    items
}

fn push_str_array_json(out: &mut String, items: &[String]) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(out, item);
    }
    out.push(']');
}

fn write_version_diff(out: &mut dyn Write, version: &str) -> bool {
    let mut s = String::from("{\"record\":\"version\",\"format\":\"1.0\",\"mo\":");
    push_json_string(&mut s, version);
    s.push_str(",\"command\":\"diff\"}\n");
    out.write_all(s.as_bytes()).is_ok() && out.flush().is_ok()
}

fn write_diags_diff(
    sources: &SourceMap,
    diags: &mut DiagBag,
    json: bool,
    version: &str,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    diags.sort();
    if json {
        if !write_version_diff(output, version) {
            return 1;
        }
        for d in diags.items() {
            if let Ok(buf) = render_diagnostic_default(
                sources,
                d,
                RenderFormat::Json,
                TerminalEncoding::Utf8,
                UNICODE_METRICS,
            ) {
                let _ = output.write_all(&buf);
            }
        }
        let totals = format!(
            "{{\"record\":\"totals\",\"errors\":{},\"dropped\":{},\"status\":1}}\n",
            diags.len(),
            diags.dropped()
        );
        let _ = output.write_all(totals.as_bytes());
        let _ = output.flush();
    } else {
        for d in diags.items() {
            if let Ok(buf) = render_diagnostic_default(
                sources,
                d,
                RenderFormat::Text,
                TerminalEncoding::Utf8,
                UNICODE_METRICS,
            ) {
                let _ = errors.write_all(&buf);
            }
        }
        let _ = errors.flush();
    }
    1
}

pub(crate) struct CapabilityWidening {
    pub(crate) package: String,
    pub(crate) before: Vec<String>,
    pub(crate) after: Vec<String>,
    pub(crate) added: Vec<String>,
}

fn dependency_capability_map(program: &CheckedProgram) -> BTreeMap<String, Vec<String>> {
    let mut edge_names: HashMap<usize, String> = HashMap::new();
    for pkg in &program.modules.packages {
        for dep in &pkg.deps {
            edge_names
                .entry(dep.target)
                .or_insert_with(|| dep.key.clone());
        }
    }
    let mut base_labels: Vec<String> = Vec::with_capacity(program.modules.packages.len());
    let mut label_counts: HashMap<String, usize> = HashMap::new();
    for (idx, pkg) in program.modules.packages.iter().enumerate().skip(1) {
        let label = pkg
            .name
            .clone()
            .or_else(|| edge_names.get(&idx).cloned())
            .unwrap_or_else(|| pkg.prefix.clone());
        *label_counts.entry(label.clone()).or_insert(0) += 1;
        base_labels.push(label);
    }
    let mut out = BTreeMap::new();
    for ((idx, pkg), base) in program
        .modules
        .packages
        .iter()
        .enumerate()
        .skip(1)
        .zip(base_labels)
    {
        let mut label = if label_counts.get(&base).copied().unwrap_or(0) > 1 {
            let key = edge_names
                .get(&idx)
                .cloned()
                .unwrap_or_else(|| pkg.prefix.clone());
            format!("{base} ({key})")
        } else {
            base
        };
        if out.contains_key(&label) {
            label = format!("{label} [{}]", pkg.prefix);
        }
        let mut caps = pkg.allow.clone().unwrap_or_default();
        caps.sort();
        caps.dedup();
        out.insert(label, caps);
    }
    out
}

fn collect_capability_widenings(
    old_p: &CheckedProgram,
    new_p: &CheckedProgram,
) -> Vec<CapabilityWidening> {
    let old_map = dependency_capability_map(old_p);
    let new_map = dependency_capability_map(new_p);
    let mut alarms = Vec::new();
    for (package, after) in new_map {
        let before = old_map.get(&package).cloned().unwrap_or_default();
        let added: Vec<String> = after
            .iter()
            .filter(|cap| !capability_allowed(&before, cap))
            .cloned()
            .collect();
        if !added.is_empty() {
            alarms.push(CapabilityWidening {
                package,
                before,
                after,
                added,
            });
        }
    }
    alarms
}

fn push_str_array_text(out: &mut String, items: &[String]) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(&sanitize_terminal_text(item));
        out.push('"');
    }
    out.push(']');
}

pub fn run_diff(opts: &DiffOptions<'_>, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let _git_guard: Option<TempDirGuard>;
    let git_old_bytes: Vec<u8>;
    let old_path: &[u8] = match opts.old_file {
        Some(old) => {
            _git_guard = None;
            old
        }
        None => {
            let new_str = String::from_utf8_lossy(opts.new_file);
            match materialize_git_head(Path::new(new_str.as_ref())) {
                Some((guard, path)) => {
                    _git_guard = Some(guard);
                    git_old_bytes = path.as_os_str().as_encoded_bytes().to_vec();
                    &git_old_bytes
                }
                None => {
                    let sources = SourceMap::new();
                    let mut diags = DiagBag::new();
                    let _ = diags.push(
                        Diagnostic::new(
                            ErrorCode::ToolPipeline,
                            Span::NONE,
                            "mo diff with one file needs Git HEAD to hold that file; pass OLD NEW explicitly",
                        )
                        .with_primary_text(new_str.as_ref()),
                    );
                    return write_diags_diff(
                        &sources,
                        &mut diags,
                        opts.json,
                        opts.version,
                        output,
                        errors,
                    );
                }
            }
        }
    };

    let mut old_s = load_side(old_path, opts.library);
    if old_s.program.is_none() {
        return write_diags_diff(
            &old_s.sources,
            &mut old_s.diags,
            opts.json,
            opts.version,
            output,
            errors,
        );
    }
    let mut new_s = if opts.migration.is_some() {
        load_side_with_upgrade_old(opts.new_file, &old_s, opts.migration, opts.library)
            .unwrap_or_else(|| load_side(opts.new_file, opts.library))
    } else {
        let mut s = load_side(opts.new_file, opts.library);
        if s.program.is_none()
            && let Some(upgraded) =
                load_side_with_upgrade_old(opts.new_file, &old_s, None, opts.library)
        {
            s = upgraded;
        }
        s
    };
    if new_s.program.is_none() {
        return write_diags_diff(
            &new_s.sources,
            &mut new_s.diags,
            opts.json,
            opts.version,
            output,
            errors,
        );
    }

    let (Some(old_p), Some(new_p)) = (old_s.program.as_ref(), new_s.program.as_ref()) else {
        return 1;
    };

    let old_caps = collect_program_caps(old_p);
    let new_caps = collect_program_caps(new_p);
    let added_caps: Vec<String> = new_caps
        .iter()
        .filter(|c| !old_caps.contains(c))
        .cloned()
        .collect();
    let removed_caps: Vec<String> = old_caps
        .iter()
        .filter(|c| !new_caps.contains(c))
        .cloned()
        .collect();

    let old_att = collect_attenuations(&old_s, old_p);
    let capability_widened = collect_capability_widenings(old_p, new_p);
    let new_att = collect_attenuations(&new_s, new_p);
    let added_att: Vec<AttenuationCall> = new_att
        .iter()
        .filter(|a| !old_att.contains(a))
        .cloned()
        .collect();
    let removed_att: Vec<AttenuationCall> = old_att
        .iter()
        .filter(|a| !new_att.contains(a))
        .cloned()
        .collect();
    let added_att_display: Vec<String> = added_att.iter().map(|a| a.display.clone()).collect();
    let removed_att_display: Vec<String> = removed_att.iter().map(|a| a.display.clone()).collect();

    let old_pub = collect_public_surface(&old_s, old_p);
    let new_pub = collect_public_surface(&new_s, new_p);
    let mut old_matched = vec![false; old_pub.len()];
    let mut new_matched = vec![false; new_pub.len()];
    for (i, op) in old_pub.iter().enumerate() {
        for (j, np) in new_pub.iter().enumerate() {
            if !new_matched[j] && op == np {
                old_matched[i] = true;
                new_matched[j] = true;
                break;
            }
        }
    }
    let mut changed_pub: Vec<(usize, usize)> = Vec::new();
    for (i, op) in old_pub.iter().enumerate() {
        if old_matched[i] {
            continue;
        }
        for (j, np) in new_pub.iter().enumerate() {
            if !new_matched[j] && op.kind == np.kind && op.name == np.name {
                old_matched[i] = true;
                new_matched[j] = true;
                changed_pub.push((i, j));
                break;
            }
        }
    }

    let mut changed_durable_actors: Vec<String> = Vec::new();
    for (actor_key, &(old_digest, old_ok)) in &old_s.durable_schemas {
        if let Some(&(new_digest, new_ok)) = new_s.durable_schemas.get(actor_key)
            && (!old_ok || !new_ok || old_digest != new_digest)
        {
            changed_durable_actors.push(actor_key.clone());
        }
    }
    let has_service = !old_s.durable_schemas.is_empty()
        || !new_s.durable_schemas.is_empty()
        || old_s.entry_service.is_some()
        || new_s.entry_service.is_some();
    let migration_required = !changed_durable_actors.is_empty();
    let state_changed =
        (old_s.entry_service.is_some() != new_s.entry_service.is_some()) || migration_required;
    let mut old_state_type = String::new();
    if let Some(es) = old_s.entry_service {
        format_type(old_p, old_p.services[es].state, &mut old_state_type);
    }
    let mut new_state_type = String::new();
    if let Some(es) = new_s.entry_service {
        format_type(new_p, new_p.services[es].state, &mut new_state_type);
    }

    let contracts = evaluate_contracts(opts, &old_s, old_p, &new_s, new_p);
    let passed_n = contracts
        .iter()
        .filter(|c| c.outcome == ContractOutcome::Passed)
        .count();
    let failed_n = contracts
        .iter()
        .filter(|c| c.outcome == ContractOutcome::Failed)
        .count();
    let sig_changed_n = contracts
        .iter()
        .filter(|c| c.outcome == ContractOutcome::SignatureChanged)
        .count();
    let removed_n = contracts
        .iter()
        .filter(|c| c.outcome == ContractOutcome::Removed)
        .count();

    let lib_mode = lib_mode_for(opts.library);
    let (alarms, migration_rehearsal) =
        crate::alarms::evaluate_trust_receipt_alarms(&crate::alarms::AlarmInputs {
            old_s: &old_s,
            old_p,
            new_s: &new_s,
            new_p,
            old_caps: &old_caps,
            added_caps: &added_caps,
            old_att: &old_att,
            new_att: &new_att,
            added_att: &added_att,
            removed_att: &removed_att,
            dep_widened: &capability_widened,
            old_pub: &old_pub,
            new_pub: &new_pub,
            old_matched: &old_matched,
            changed_pub: &changed_pub,
            contracts: &contracts,
            changed_durable_actors: &changed_durable_actors,
            data_dir: opts.data_dir,
            migration: opts.migration,
            library: opts.library,
            library_mode: &lib_mode,
        });

    let exit_code = if failed_n != 0 {
        1
    } else if !alarms.is_empty() && !opts.allow_alarms {
        3
    } else {
        0
    };
    let mut out = String::with_capacity(4096);

    if opts.json {
        if !write_version_diff(output, opts.version) {
            return 1;
        }
        out.push_str("{\"record\":\"diff\",\"authority\":{\"capabilities\":{\"before\":");
        push_str_array_json(&mut out, &old_caps);
        out.push_str(",\"after\":");
        push_str_array_json(&mut out, &new_caps);
        out.push_str(",\"added\":");
        push_str_array_json(&mut out, &added_caps);
        out.push_str(",\"removed\":");
        push_str_array_json(&mut out, &removed_caps);
        out.push_str("},\"attenuations\":{\"added\":");
        push_str_array_json(&mut out, &added_att_display);
        out.push_str(",\"removed\":");
        push_str_array_json(&mut out, &removed_att_display);
        out.push_str("},\"capability_widened\":[");
        for (i, alarm) in capability_widened.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"package\":");
            push_json_string(&mut out, &alarm.package);
            out.push_str(",\"before\":");
            push_str_array_json(&mut out, &alarm.before);
            out.push_str(",\"after\":");
            push_str_array_json(&mut out, &alarm.after);
            out.push_str(",\"added\":");
            push_str_array_json(&mut out, &alarm.added);
            out.push('}');
        }
        out.push_str("]},\"public\":{\"added\":[");

        let mut first = true;
        for (j, np) in new_pub.iter().enumerate() {
            if new_matched[j] {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"kind\":");
            push_json_string(&mut out, np.kind);
            out.push_str(",\"name\":");
            push_json_string(&mut out, &np.name);
            out.push_str(",\"signature\":");
            push_json_string(&mut out, &np.sig);
            out.push('}');
        }
        out.push_str("],\"removed\":[");
        first = true;
        for (i, op) in old_pub.iter().enumerate() {
            if old_matched[i] {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"kind\":");
            push_json_string(&mut out, op.kind);
            out.push_str(",\"name\":");
            push_json_string(&mut out, &op.name);
            out.push_str(",\"signature\":");
            push_json_string(&mut out, &op.sig);
            out.push('}');
        }
        out.push_str("],\"changed\":[");
        for (idx, &(oi, ni)) in changed_pub.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let op = &old_pub[oi];
            let np = &new_pub[ni];
            out.push_str("{\"kind\":");
            push_json_string(&mut out, np.kind);
            out.push_str(",\"name\":");
            push_json_string(&mut out, &np.name);
            out.push_str(",\"before\":");
            push_json_string(&mut out, &op.sig);
            out.push_str(",\"after\":");
            push_json_string(&mut out, &np.sig);
            out.push('}');
        }
        let _ = write!(
            out,
            "]}},\"state\":{{\"has_service\":{has_service},\"changed\":{state_changed},\"migration_required\":{migration_required},\"before\":"
        );
        if old_s.entry_service.is_some() {
            out.push_str("{\"type\":");
            push_json_string(&mut out, &old_state_type);
            let _ = write!(out, ",\"schema\":\"{}\"}}", hex_encode(&old_s.state_schema));
        } else {
            out.push_str("null");
        }
        out.push_str(",\"after\":");
        if new_s.entry_service.is_some() {
            out.push_str("{\"type\":");
            push_json_string(&mut out, &new_state_type);
            let _ = write!(out, ",\"schema\":\"{}\"}}", hex_encode(&new_s.state_schema));
        } else {
            out.push_str("null");
        }
        let _ = write!(
            out,
            "}},\"contracts\":{{\"passed\":{passed_n},\"failed\":{failed_n},\"signature_changed\":{sig_changed_n},\"removed\":{removed_n},\"items\":["
        );
        for (i, c) in contracts.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            push_json_string(&mut out, &c.name);
            out.push_str(",\"kind\":");
            push_json_string(&mut out, c.kind);
            let _ = write!(out, ",\"outcome\":\"{}\"}}", c.outcome.as_str());
        }
        out.push_str("]},\"alarms\":[");
        for (i, alarm) in alarms.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"kind\":");
            push_json_string(&mut out, alarm.kind);
            out.push_str(",\"subject\":");
            push_json_string(&mut out, &alarm.subject);
            out.push_str(",\"detail\":");
            push_json_string(&mut out, &alarm.detail);
            out.push('}');
        }
        out.push_str("],\"migration_rehearsal\":");
        match &migration_rehearsal {
            None => out.push_str("null"),
            Some(mr) => {
                let _ = write!(
                    out,
                    "{{\"attempted\":{},\"verified\":{},\"source\":",
                    mr.attempted, mr.verified
                );
                push_json_string(&mut out, mr.source);
                out.push_str(",\"migration\":");
                match &mr.migration {
                    Some(m) => push_json_string(&mut out, m),
                    None => out.push_str("null"),
                }
                out.push_str(",\"message\":");
                push_json_string(&mut out, &mr.message);
                out.push('}');
            }
        }
        let _ = writeln!(out, "}}");
        let _ = writeln!(
            out,
            "{{\"record\":\"totals\",\"errors\":0,\"dropped\":0,\"status\":{exit_code}}}"
        );
        if output.write_all(out.as_bytes()).is_err() || output.flush().is_err() {
            return 1;
        }
        exit_code
    } else {
        out.push_str("authority:\n");
        if added_caps.is_empty()
            && removed_caps.is_empty()
            && added_att.is_empty()
            && removed_att.is_empty()
            && capability_widened.is_empty()
        {
            out.push_str("  unchanged\n");
        } else {
            for c in &added_caps {
                let _ = writeln!(out, "  + capability {c}");
            }
            for c in &removed_caps {
                let _ = writeln!(out, "  - capability {c}");
            }
            for a in &added_att_display {
                let _ = writeln!(out, "  + attenuation {}", sanitize_terminal_text(a));
            }
            for a in &removed_att_display {
                let _ = writeln!(out, "  - attenuation {}", sanitize_terminal_text(a));
            }
            for alarm in &capability_widened {
                out.push_str("  ! capability_widened: dependency ");
                out.push_str(&sanitize_terminal_text(&alarm.package));
                out.push(' ');
                push_str_array_text(&mut out, &alarm.before);
                out.push_str(" -> ");
                push_str_array_text(&mut out, &alarm.after);
                out.push_str(" (+");
                push_str_array_text(&mut out, &alarm.added);
                out.push_str(")\n");
            }
        }

        out.push_str("public:\n");
        let any_pub = !changed_pub.is_empty()
            || new_matched.iter().any(|&m| !m)
            || old_matched.iter().any(|&m| !m);
        if !any_pub {
            out.push_str("  unchanged\n");
        } else {
            for (j, np) in new_pub.iter().enumerate() {
                if !new_matched[j] {
                    let _ = writeln!(
                        out,
                        "  + {} {}: {}",
                        np.kind,
                        sanitize_terminal_text(&np.name),
                        sanitize_terminal_text(&np.sig)
                    );
                }
            }
            for (i, op) in old_pub.iter().enumerate() {
                if !old_matched[i] {
                    let _ = writeln!(
                        out,
                        "  - {} {}: {}",
                        op.kind,
                        sanitize_terminal_text(&op.name),
                        sanitize_terminal_text(&op.sig)
                    );
                }
            }
            for &(oi, ni) in &changed_pub {
                let op = &old_pub[oi];
                let np = &new_pub[ni];
                let _ = writeln!(
                    out,
                    "  ~ {} {}: {} -> {}",
                    np.kind,
                    sanitize_terminal_text(&np.name),
                    sanitize_terminal_text(&op.sig),
                    sanitize_terminal_text(&np.sig)
                );
            }
        }

        out.push_str("state:\n");
        if !has_service {
            out.push_str("  no service\n");
        } else if !state_changed {
            let _ = writeln!(
                out,
                "  unchanged ({})",
                sanitize_terminal_text(&new_state_type)
            );
        } else if migration_required {
            let _ = writeln!(
                out,
                "  changed: {} -> {} (migration required)",
                sanitize_terminal_text(&old_state_type),
                sanitize_terminal_text(&new_state_type)
            );
        } else if old_s.entry_service.is_none() {
            let _ = writeln!(
                out,
                "  + service state {}",
                sanitize_terminal_text(&new_state_type)
            );
        } else {
            let _ = writeln!(
                out,
                "  - service state {}",
                sanitize_terminal_text(&old_state_type)
            );
        }

        let _ = writeln!(
            out,
            "contracts: {passed_n} passed, {failed_n} failed, {sig_changed_n} signature_changed, {removed_n} removed"
        );
        for c in &contracts {
            if c.outcome == ContractOutcome::Passed {
                continue;
            }
            let _ = writeln!(
                out,
                "  {} {}",
                c.outcome.as_str(),
                sanitize_terminal_text(&c.name)
            );
        }

        if let Some(ref mr) = migration_rehearsal {
            let status_word = if mr.verified {
                "verified"
            } else {
                "unverified"
            };
            let _ = writeln!(
                out,
                "migration_rehearsal: {status_word} ({}) — {}",
                mr.source,
                sanitize_terminal_text(&mr.message)
            );
        }
        if !alarms.is_empty() {
            let _ = writeln!(out, "alarms ({}):", alarms.len());
            for alarm in &alarms {
                let _ = writeln!(
                    out,
                    "  ! {}: {} — {}",
                    alarm.kind,
                    sanitize_terminal_text(&alarm.subject),
                    sanitize_terminal_text(&alarm.detail)
                );
            }
        }

        if output.write_all(out.as_bytes()).is_err() || output.flush().is_err() {
            let _ = writeln!(errors, "mo diff: could not write output");
            return 1;
        }
        exit_code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "Mo Test")
            .env("GIT_AUTHOR_EMAIL", "mo@example.com")
            .env("GIT_COMMITTER_NAME", "Mo Test")
            .env("GIT_COMMITTER_EMAIL", "mo@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn single_file_git_head_diff_includes_mo_toml_dependencies() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random test suffix");
        let repo =
            std::env::temp_dir().join(format!("mo-diff-manifest-{}", u64::from_le_bytes(rnd)));
        fs::create_dir_all(&repo).expect("create temp repo");
        let _guard = TempDirGuard { path: repo.clone() };

        let dep_src = repo.join("dep").join("src");
        let app_dir = repo.join("app");
        fs::create_dir_all(&dep_src).expect("create dep/src");
        fs::create_dir_all(&app_dir).expect("create app");

        fs::write(
            dep_src.join("helper.mo"),
            "module Helper\nexpose greet\nfn greet() : Text\n  \"hi\"\nend\n",
        )
        .expect("write helper.mo");
        fs::write(
            app_dir.join("mo.toml"),
            "[package]\nname = \"diff-app\"\n[dependencies]\nhelper = { path = \"../dep\" }\n",
        )
        .expect("write mo.toml");
        let main_mo = app_dir.join("main.mo");
        fs::write(
            &main_mo,
            "module Main\nexpose run_it\nuse Helper\nfn run_it() : Text\n  promise \"nonempty\"\n    result.byte_count > 0\n  allows result: \"ok\"\n  forbids result: \"\"\n  end\n  Helper.greet()\nend\n",
        )
        .expect("write initial main.mo");

        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        fs::write(
            &main_mo,
            "module Main\nexpose run_it, ping\nuse Helper\nfn run_it() : Text\n  promise \"nonempty\"\n    result.byte_count > 0\n  allows result: \"ok\"\n  forbids result: \"\"\n  end\n  Helper.greet()\nend\nfn ping() : Text\n  \"pong\"\nend\n",
        )
        .expect("write updated main.mo");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_diff(
            &DiffOptions {
                old_file: None,
                new_file: main_mo.as_os_str().as_encoded_bytes(),
                data_dir: None,
                migration: None,
                allow_alarms: false,
                json: false,
                library: None,
                version: "test",
            },
            &mut out,
            &mut err,
        );
        let out_str = String::from_utf8_lossy(&out);
        let err_str = String::from_utf8_lossy(&err);
        assert_eq!(code, 0, "stderr: {err_str}\nstdout: {out_str}");
        assert!(
            out_str.contains("+ function Main.ping"),
            "unexpected diff output:\n{out_str}"
        );
    }

    #[test]
    fn http_server_allow_bind_removal_is_reported_in_authority_diff() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random test suffix");
        let dir =
            std::env::temp_dir().join(format!("mo-diff-allow-bind-{}", u64::from_le_bytes(rnd)));
        fs::create_dir_all(dir.join("v1")).expect("create v1");
        fs::create_dir_all(dir.join("v2")).expect("create v2");
        let _guard = TempDirGuard { path: dir.clone() };

        let v1 = dir.join("v1/main.mo");
        let v2 = dir.join("v2/main.mo");
        fs::write(
            &v1,
            "module Main\nuse HttpServer\nfn main(http: HttpServer)\n  narrowed = http.allow_bind(\"127.0.0.1\", 8080)\n  case narrowed.bind(\"127.0.0.1\", 8080, None, 1024, 1.second)\n    Ok(l): l.close\n    Error(_): Unit\n  end\nend\n",
        )
        .expect("write v1");
        fs::write(
            &v2,
            "module Main\nuse HttpServer\nfn main(http: HttpServer)\n  case http.bind(\"0.0.0.0\", 9999, None, 1024, 1.second)\n    Ok(l): l.close\n    Error(_): Unit\n  end\nend\n",
        )
        .expect("write v2");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_diff(
            &DiffOptions {
                old_file: Some(v1.as_os_str().as_encoded_bytes()),
                new_file: v2.as_os_str().as_encoded_bytes(),
                data_dir: None,
                migration: None,
                allow_alarms: false,
                json: false,
                library: None,
                version: "test",
            },
            &mut out,
            &mut err,
        );
        let out_str = String::from_utf8_lossy(&out);
        let err_str = String::from_utf8_lossy(&err);
        assert_eq!(code, 3, "stderr: {err_str}\nstdout: {out_str}");
        assert!(
            out_str.contains("- attenuation HttpServer.allow_bind(\"127.0.0.1\", 8080)"),
            "unexpected diff output:\n{out_str}"
        );
    }

    #[test]
    fn dependency_capability_widening_emits_alarm_in_text_and_json() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random test suffix");
        let dir = std::env::temp_dir().join(format!("mo-diff-widened-{}", u64::from_le_bytes(rnd)));
        fs::create_dir_all(dir.join("dep")).expect("create dep");
        fs::create_dir_all(dir.join("v1")).expect("create v1");
        fs::create_dir_all(dir.join("v2")).expect("create v2");
        let _guard = TempDirGuard { path: dir.clone() };

        fs::write(
            dir.join("dep/mo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n",
        )
        .expect("write dep manifest");
        fs::write(
            dir.join("dep/helper.mo"),
            "module Helper\nexpose greet\nfn greet() : Text\n  \"hi\"\nend\n",
        )
        .expect("write dep source");

        let main_src = "module Main\nuse Helper\nfn main(console: Console)\n  console.print(Helper.greet())\nend\n";
        fs::write(
            dir.join("v1/mo.toml"),
            "[package]\nname = \"app\"\n[dependencies]\nhelper = { path = \"../dep\", allow = [\"ReadFiles\"] }\n",
        )
        .expect("write v1 manifest");
        fs::write(dir.join("v1/main.mo"), main_src).expect("write v1 main");

        fs::write(
            dir.join("v2/mo.toml"),
            "[package]\nname = \"app\"\n[dependencies]\nhelper = { path = \"../dep\", allow = [\"Files\", \"Network\"] }\n",
        )
        .expect("write v2 manifest");
        fs::write(dir.join("v2/main.mo"), main_src).expect("write v2 main");

        let v1 = dir.join("v1/main.mo");
        let v2 = dir.join("v2/main.mo");

        let mut text_out = Vec::new();
        let mut err = Vec::new();
        let code = run_diff(
            &DiffOptions {
                old_file: Some(v1.as_os_str().as_encoded_bytes()),
                new_file: v2.as_os_str().as_encoded_bytes(),
                data_dir: None,
                migration: None,
                allow_alarms: false,
                json: false,
                library: None,
                version: "test",
            },
            &mut text_out,
            &mut err,
        );
        let text_str = String::from_utf8_lossy(&text_out);
        assert_eq!(code, 3, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            text_str.contains("! capability_widened: dependency helper [\"ReadFiles\"] -> [\"Files\", \"Network\"] (+[\"Files\", \"Network\"])"),
            "missing widening alarm in text output:\n{text_str}"
        );

        let mut json_out = Vec::new();
        err.clear();
        let code = run_diff(
            &DiffOptions {
                old_file: Some(v1.as_os_str().as_encoded_bytes()),
                new_file: v2.as_os_str().as_encoded_bytes(),
                data_dir: None,
                migration: None,
                allow_alarms: false,
                json: true,
                library: None,
                version: "test",
            },
            &mut json_out,
            &mut err,
        );
        let json_str = String::from_utf8_lossy(&json_out);
        assert_eq!(code, 3, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            json_str.contains("\"capability_widened\":[{\"package\":\"helper\",\"before\":[\"ReadFiles\"],\"after\":[\"Files\",\"Network\"],\"added\":[\"Files\",\"Network\"]}]"),
            "missing widening alarm in json output:\n{json_str}"
        );

        let mut narrow_out = Vec::new();
        err.clear();
        let code = run_diff(
            &DiffOptions {
                old_file: Some(v2.as_os_str().as_encoded_bytes()),
                new_file: v1.as_os_str().as_encoded_bytes(),
                data_dir: None,
                migration: None,
                allow_alarms: false,
                json: true,
                library: None,
                version: "test",
            },
            &mut narrow_out,
            &mut err,
        );
        let narrow_str = String::from_utf8_lossy(&narrow_out);
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            narrow_str.contains("\"capability_widened\":[]"),
            "narrowing Files->ReadFiles must not alarm:\n{narrow_str}"
        );
    }

    #[test]
    fn duplicate_package_names_do_not_hide_capability_widening() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("random test suffix");
        let dir = std::env::temp_dir().join(format!("mo-diff-dup-{}", u64::from_le_bytes(rnd)));
        fs::create_dir_all(dir.join("dep_a")).expect("dep_a");
        fs::create_dir_all(dir.join("dep_b")).expect("dep_b");
        fs::create_dir_all(dir.join("v1")).expect("v1");
        fs::create_dir_all(dir.join("v2")).expect("v2");
        let _guard = TempDirGuard { path: dir.clone() };

        fs::write(
            dir.join("dep_a/mo.toml"),
            "[package]\nname = \"shared\"\nversion = \"1.0.0\"\n",
        )
        .expect("a toml");
        fs::write(
            dir.join("dep_a/mod-a.mo"),
            "module ModA\nexpose a\nfn a() : Int\n  1\nend\n",
        )
        .expect("a src");
        fs::write(
            dir.join("dep_b/mo.toml"),
            "[package]\nname = \"shared\"\nversion = \"2.0.0\"\n",
        )
        .expect("b toml");
        fs::write(
            dir.join("dep_b/mod-b.mo"),
            "module ModB\nexpose b\nfn b() : Int\n  2\nend\n",
        )
        .expect("b src");

        let main_src = "module Main\nuse DepA.ModA as A\nuse DepB.ModB as B\nfn main(console: Console)\n  console.print(\"#{A.a() + B.b()}\")\nend\n";
        fs::write(
            dir.join("v1/mo.toml"),
            "[package]\nname = \"app\"\n[dependencies]\ndep-a = { path = \"../dep_a\", allow = [] }\ndep-b = { path = \"../dep_b\", allow = [] }\n",
        )
        .expect("v1 toml");
        fs::write(dir.join("v1/main.mo"), main_src).expect("v1 main");

        fs::write(
            dir.join("v2/mo.toml"),
            "[package]\nname = \"app\"\n[dependencies]\ndep-a = { path = \"../dep_a\", allow = [\"Network\"] }\ndep-b = { path = \"../dep_b\", allow = [] }\n",
        )
        .expect("v2 toml");
        fs::write(dir.join("v2/main.mo"), main_src).expect("v2 main");

        let mut json_out = Vec::new();
        let mut err = Vec::new();
        let code = run_diff(
            &DiffOptions {
                old_file: Some(dir.join("v1/main.mo").as_os_str().as_encoded_bytes()),
                new_file: dir.join("v2/main.mo").as_os_str().as_encoded_bytes(),
                data_dir: None,
                migration: None,
                allow_alarms: false,
                json: true,
                library: None,
                version: "test",
            },
            &mut json_out,
            &mut err,
        );
        let json_str = String::from_utf8_lossy(&json_out);
        assert_eq!(code, 3, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            json_str.contains("\"added\":[\"Network\"]"),
            "same-named dep widening must still alarm:\n{json_str}"
        );
    }
}
