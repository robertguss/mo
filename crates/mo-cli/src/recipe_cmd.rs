use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mo_base::{DiagBag, SourceMap, module_path};
use mo_check::{LibraryMode, LoadOptions, check_program, is_capability_name, load_program_bytes};
use mo_def::limits::{MO_CLI_CHECK_SIZE, MO_LIMIT_FILE_SIZE, MO_LIMIT_MANIFEST_SIZE};
use mo_service::binary::push_json_string;
use mo_test::{TestConfig, TestTotals};
use sha2::{Digest, Sha256};

use crate::cli::{Cli, Command};
use crate::fs_util::bytes_to_path;
use crate::render::{write_diagnostics, write_version};
use crate::test_cmd::test_config_from_cli;

static RECIPE_SEQ: AtomicU64 = AtomicU64::new(1);

struct RecipeManifest {
    name: String,
    summary: String,
    module: String,
    allow: Vec<String>,
    exports: Vec<String>,
    spec_file: String,
    recipe_dir: PathBuf,
}

struct TempWorkspace {
    dir: PathBuf,
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, b) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_quotes => escaped = true,
            b'"' => in_quotes = !in_quotes,
            b'#' if !in_quotes => return line[..idx].trim_end(),
            _ => {}
        }
    }
    line
}

fn parse_quoted(val: &str) -> Result<String, String> {
    let bytes = val.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err(format!("expected quoted string in recipe.toml, got {val}"));
    }
    let mut out = String::new();
    let mut chars = val[1..val.len() - 1].chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            return Err(format!("unescaped quote in recipe.toml string: {val}"));
        }
        if c == '\\' {
            let esc = chars
                .next()
                .ok_or_else(|| "unterminated escape in recipe.toml".to_string())?;
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                _ => return Err(format!("unsupported escape '\\{esc}' in recipe.toml")),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn parse_array(val: &str) -> Result<Vec<String>, String> {
    let inner = val
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("expected list in recipe.toml, got {val}"))?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, b) in inner.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_quotes => escaped = true,
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                items.push(parse_quoted(inner[start..idx].trim())?);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return Err("unterminated string in recipe.toml list".to_string());
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        items.push(parse_quoted(tail)?);
    }
    Ok(items)
}

fn load_recipe_manifest(raw_path: &Path) -> Result<RecipeManifest, String> {
    let meta = fs::symlink_metadata(raw_path)
        .map_err(|e| format!("cannot access recipe '{}': {e}", raw_path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "recipe path '{}' must not be a symbolic link",
            raw_path.display()
        ));
    }
    let (recipe_dir, manifest_path) = if meta.is_dir() {
        (raw_path.to_path_buf(), raw_path.join("recipe.toml"))
    } else if meta.is_file() {
        let parent = raw_path
            .parent()
            .ok_or_else(|| "recipe.toml has no parent directory".to_string())?;
        (parent.to_path_buf(), raw_path.to_path_buf())
    } else {
        return Err(format!(
            "recipe path '{}' must be a directory or recipe.toml file",
            raw_path.display()
        ));
    };

    let m_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|e| format!("missing '{}': {e}", manifest_path.display()))?;
    if m_meta.file_type().is_symlink() || !m_meta.is_file() {
        return Err("recipe.toml must be a regular file".to_string());
    }
    if m_meta.len() > MO_LIMIT_MANIFEST_SIZE {
        return Err("recipe.toml exceeds manifest size limit".to_string());
    }
    let mut raw_bytes = Vec::new();
    fs::File::open(&manifest_path)
        .map_err(|e| format!("cannot read '{}': {e}", manifest_path.display()))?
        .take(MO_LIMIT_MANIFEST_SIZE + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| format!("cannot read '{}': {e}", manifest_path.display()))?;
    if raw_bytes.len() as u64 > MO_LIMIT_MANIFEST_SIZE {
        return Err("recipe.toml exceeds manifest size limit".to_string());
    }
    let text = String::from_utf8(raw_bytes)
        .map_err(|_| format!("'{}' is not valid UTF-8", manifest_path.display()))?;

    let mut in_recipe = false;
    let mut seen_keys = HashSet::new();
    let mut name = None;
    let mut summary = String::new();
    let mut module = None;
    let mut allow = Vec::new();
    let mut exports = Vec::new();
    let mut spec_file = "spec.mo".to_string();

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line.trim()).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim();
            if sec == "recipe" {
                if in_recipe {
                    return Err("duplicate [recipe] section in recipe.toml".to_string());
                }
                in_recipe = true;
                continue;
            }
            return Err(format!(
                "unsupported section '[{sec}]' in recipe.toml (only [recipe] is permitted)"
            ));
        }
        if !in_recipe {
            return Err("recipe.toml keys must appear under [recipe]".to_string());
        }
        let (key, val) = line
            .split_once('=')
            .ok_or_else(|| format!("malformed line in recipe.toml: {line}"))?;
        let key = key.trim();
        let val = val.trim();
        if !seen_keys.insert(key.to_string()) {
            return Err(format!("duplicate key '{key}' in recipe.toml"));
        }
        match key {
            "name" => name = Some(parse_quoted(val)?),
            "summary" => summary = parse_quoted(val)?,
            "module" => module = Some(parse_quoted(val)?),
            "allow" => allow = parse_array(val)?,
            "exports" => exports = parse_array(val)?,
            "spec" => spec_file = parse_quoted(val)?,
            "build" | "hooks" | "scripts" | "postinstall" | "preinstall" | "macros" => {
                return Err(format!(
                    "key '{key}' is forbidden in recipe.toml (Layer 0: zero build-time execution)"
                ));
            }
            other => return Err(format!("unknown key '{other}' in recipe.toml")),
        }
    }

    let name = name.ok_or_else(|| "recipe.toml is missing name".to_string())?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!("invalid recipe name '{name}'"));
    }
    let module = module.ok_or_else(|| "recipe.toml is missing module".to_string())?;
    if module_path(module.as_bytes()).is_err() {
        return Err(format!("invalid Mo module name '{module}' in recipe.toml"));
    }
    for cap in &allow {
        if !is_capability_name(cap) {
            return Err(format!("unknown capability '{cap}' in recipe.toml allow"));
        }
    }
    let mut seen_exports = HashSet::with_capacity(exports.len());
    for exp in &exports {
        if exp.is_empty()
            || !exp
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'?')
        {
            return Err(format!("invalid export name '{exp}' in recipe.toml"));
        }
        if !seen_exports.insert(exp.as_str()) {
            return Err(format!("duplicate export '{exp}' in recipe.toml"));
        }
    }
    if spec_file.len() <= 3
        || !spec_file.ends_with(".mo")
        || spec_file.starts_with('.')
        || spec_file.contains('/')
        || spec_file.contains('\\')
        || spec_file.contains("..")
        || spec_file.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid spec file '{spec_file}' in recipe.toml"));
    }

    Ok(RecipeManifest {
        name,
        summary,
        module,
        allow,
        exports,
        spec_file,
        recipe_dir,
    })
}

fn push_json_str_list(out: &mut String, items: &[String]) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(out, item);
    }
    out.push(']');
}

fn fail_recipe_msg(
    cli: &Cli,
    recipe: Option<&RecipeManifest>,
    message: &str,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    if cli.json {
        let _ = write_version(output, Command::Check);
        let mut line = String::from("{\"record\":\"recipe-check\",\"verdict\":\"fail\",\"error\":");
        push_json_string(&mut line, message);
        if let Some(r) = recipe {
            line.push_str(",\"recipe\":");
            push_json_string(&mut line, &r.name);
            line.push_str(",\"module\":");
            push_json_string(&mut line, &r.module);
        }
        line.push_str("}\n{\"record\":\"totals\",\"errors\":1,\"dropped\":0,\"status\":1}\n");
        let _ = output.write_all(line.as_bytes());
    } else {
        let _ = writeln!(errors, "mo check --recipe: {message}");
    }
    1
}

fn format_allow_toml(allow: &[String]) -> String {
    let mut out = String::from("[");
    for (i, cap) in allow.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(cap);
        out.push('"');
    }
    out.push(']');
    out
}

fn create_private_temp_workspace(recipe_name: &str) -> Result<TempWorkspace, String> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for attempt in 0u64..16 {
        let seq = RECIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut rh = RandomState::new().build_hasher();
        rh.write_u64(seq);
        rh.write_u64(attempt);
        let mut h = Sha256::new();
        h.update(pid.to_le_bytes());
        h.update(seq.to_le_bytes());
        h.update(attempt.to_le_bytes());
        h.update(now.to_le_bytes());
        h.update(rh.finish().to_le_bytes());
        let digest = h.finalize();
        let mut token = String::with_capacity(32);
        for b in &digest[..16] {
            let _ = std::fmt::Write::write_fmt(&mut token, format_args!("{b:02x}"));
        }
        let dir = base.join(format!("mo-recipe-{recipe_name}-{token}"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok(TempWorkspace { dir }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create private staging directory: {e}")),
        }
    }
    Err("could not allocate unique staging directory".to_string())
}

fn read_bounded_file(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("file exceeds source size limit".to_string());
    }
    Ok(bytes)
}

pub fn run_recipe_check(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let Some(recipe_raw) = cli.recipe.as_deref() else {
        return fail_recipe_msg(cli, None, "missing --recipe PATH", output, errors);
    };
    let recipe_path = bytes_to_path(recipe_raw);
    let recipe = match load_recipe_manifest(&recipe_path) {
        Ok(r) => r,
        Err(msg) => return fail_recipe_msg(cli, None, &msg, output, errors),
    };

    let spec_src_path = recipe.recipe_dir.join(&recipe.spec_file);
    let spec_meta = match fs::symlink_metadata(&spec_src_path) {
        Ok(m) => m,
        Err(e) => {
            return fail_recipe_msg(
                cli,
                Some(&recipe),
                &format!("missing recipe spec '{}': {e}", spec_src_path.display()),
                output,
                errors,
            );
        }
    };
    if spec_meta.file_type().is_symlink() || !spec_meta.is_file() {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            "recipe spec must be a regular file, not a symbolic link",
            output,
            errors,
        );
    }
    if spec_meta.len() > MO_LIMIT_FILE_SIZE {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            "recipe spec exceeds file size limit",
            output,
            errors,
        );
    }
    let spec_bytes = match read_bounded_file(&spec_src_path, MO_LIMIT_FILE_SIZE) {
        Ok(b) => b,
        Err(e) => {
            return fail_recipe_msg(
                cli,
                Some(&recipe),
                &format!("cannot read recipe spec: {e}"),
                output,
                errors,
            );
        }
    };

    let impl_path = cli.file_path(0);
    let impl_meta = match fs::metadata(&impl_path) {
        Ok(m) => m,
        Err(e) => {
            return fail_recipe_msg(
                cli,
                Some(&recipe),
                &format!("cannot read implementation '{}': {e}", impl_path.display()),
                output,
                errors,
            );
        }
    };
    if !impl_meta.is_file() || impl_meta.len() > MO_LIMIT_FILE_SIZE {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            "implementation must be a regular file within the source size limit",
            output,
            errors,
        );
    }
    let impl_bytes = match read_bounded_file(&impl_path, MO_LIMIT_FILE_SIZE) {
        Ok(b) => b,
        Err(e) => {
            return fail_recipe_msg(
                cli,
                Some(&recipe),
                &format!("cannot read implementation '{}': {e}", impl_path.display()),
                output,
                errors,
            );
        }
    };

    let Ok(mod_rel) = module_path(recipe.module.as_bytes()) else {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            "invalid recipe module name",
            output,
            errors,
        );
    };

    let guard = match create_private_temp_workspace(&recipe.name) {
        Ok(g) => g,
        Err(msg) => return fail_recipe_msg(cli, Some(&recipe), &msg, output, errors),
    };
    let tmp_dir = guard.dir.clone();

    let impl_dest = tmp_dir.join("impl_pkg").join(&mod_rel);
    if let Some(parent) = impl_dest.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!("cannot create staging directory: {e}"),
            output,
            errors,
        );
    }
    if let Err(e) = fs::write(
        tmp_dir.join("impl_pkg/mo.toml"),
        "[package]\nname = \"recipe-impl\"\nversion = \"0.1.0\"\n",
    ) {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!("cannot stage impl manifest: {e}"),
            output,
            errors,
        );
    }
    if let Err(e) = fs::write(&impl_dest, &impl_bytes) {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!("cannot stage implementation: {e}"),
            output,
            errors,
        );
    }
    let root_manifest = format!(
        "[package]\nname = \"recipe-verify\"\nversion = \"0.1.0\"\n\n[dependencies]\nrecipe-impl = {{ path = \"./impl_pkg\", allow = {} }}\n",
        format_allow_toml(&recipe.allow)
    );
    if let Err(e) = fs::write(tmp_dir.join("mo.toml"), &root_manifest) {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!("cannot stage verification manifest: {e}"),
            output,
            errors,
        );
    }
    let staged_spec = tmp_dir.join(&recipe.spec_file);
    if let Err(e) = fs::write(&staged_spec, &spec_bytes) {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!("cannot stage recipe spec: {e}"),
            output,
            errors,
        );
    }

    let lib_mode = match cli.library.as_deref() {
        Some(dir) => LibraryMode::Directory(bytes_to_path(dir).into_owned()),
        None => LibraryMode::default_embedded(),
    };
    let opts = LoadOptions {
        library: lib_mode,
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let staged_spec_bytes = staged_spec.as_os_str().as_encoded_bytes();
    let loaded = load_program_bytes(&mut sources, staged_spec_bytes, &opts, &mut diags);
    let checked = loaded
        .filter(|_| !diags.has_any())
        .and_then(|set| check_program(Some(&sources), set, &mut diags));

    if diags.has_any() || checked.is_none() {
        if cli.json {
            let _ = write_version(output, Command::Check);
        }
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Check,
            &sources,
            &mut diags,
            None,
        );
        return 1;
    }
    let Some(program) = checked else {
        return 1;
    };

    let Some(impl_mod) = program
        .modules
        .modules
        .iter()
        .find(|m| m.is_dependency() && m.local_name == recipe.module)
    else {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!(
                "implementation does not define required module '{}'",
                recipe.module
            ),
            output,
            errors,
        );
    };

    let mut missing_exports = Vec::new();
    let scope = program.interfaces.scope(impl_mod.id);
    for req_export in &recipe.exports {
        let found = scope
            .find_symbol(req_export.as_bytes())
            .is_some_and(|sym| sym.exported);
        if !found {
            missing_exports.push(req_export.clone());
        }
    }
    if !missing_exports.is_empty() {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            &format!(
                "module '{}' is missing required recipe export(s): {}",
                recipe.module,
                missing_exports.join(", ")
            ),
            output,
            errors,
        );
    }

    let mut cfg: TestConfig = test_config_from_cli(cli);
    cfg.json = false;
    let mut test_diags = DiagBag::new();
    let Some(selection) = mo_test::select_tests(&program, &cfg, &mut test_diags) else {
        if cli.json {
            let _ = write_version(output, Command::Check);
        }
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Check,
            &sources,
            &mut test_diags,
            None,
        );
        return 1;
    };
    if selection.items.is_empty() {
        return fail_recipe_msg(
            cli,
            Some(&recipe),
            "recipe spec defines no tests, examples, or promises",
            output,
            errors,
        );
    }

    let mut totals = TestTotals::default();
    let mut test_log = Vec::new();
    mo_test::run_tests(
        &cfg,
        &program,
        &sources,
        &selection,
        &mut test_log,
        &mut test_diags,
        &mut totals,
    );

    let ok =
        !test_diags.has_any() && totals.failed == 0 && totals.stopped == 0 && totals.passed > 0;
    if !ok {
        if cli.json {
            if test_diags.has_any() {
                let mut diag_buf = Vec::new();
                let mut dummy = Vec::new();
                let _ = write_diagnostics(
                    &mut dummy,
                    &mut diag_buf,
                    false,
                    Command::Check,
                    &sources,
                    &mut test_diags,
                    None,
                );
                test_log.extend_from_slice(&diag_buf);
            }
            let _ = write_version(output, Command::Check);
            let mut line = String::from("{\"record\":\"recipe-check\",\"recipe\":");
            push_json_string(&mut line, &recipe.name);
            line.push_str(",\"module\":");
            push_json_string(&mut line, &recipe.module);
            line.push_str(",\"allow\":");
            push_json_str_list(&mut line, &recipe.allow);
            line.push_str(",\"exports\":");
            push_json_str_list(&mut line, &recipe.exports);
            line.push_str(&format!(
                ",\"passed\":{},\"failed\":{},\"stopped\":{},\"verdict\":\"fail\",\"details\":",
                totals.passed, totals.failed, totals.stopped
            ));
            push_json_string(&mut line, &String::from_utf8_lossy(&test_log));
            line.push_str("}\n{\"record\":\"totals\",\"errors\":1,\"dropped\":0,\"status\":1}\n");
            let _ = output.write_all(line.as_bytes());
        } else {
            let _ = errors.write_all(&test_log);
            if test_diags.has_any() {
                let _ = write_diagnostics(
                    output,
                    errors,
                    false,
                    Command::Check,
                    &sources,
                    &mut test_diags,
                    None,
                );
            }
            let _ = writeln!(
                errors,
                "recipe {} ({}) failed: {} passed, {} failed, {} stopped",
                recipe.name, recipe.module, totals.passed, totals.failed, totals.stopped
            );
        }
        return 1;
    }

    if cli.json {
        let _ = write_version(output, Command::Check);
        let mut line = String::from("{\"record\":\"recipe-check\",\"recipe\":");
        push_json_string(&mut line, &recipe.name);
        if !recipe.summary.is_empty() {
            line.push_str(",\"summary\":");
            push_json_string(&mut line, &recipe.summary);
        }
        line.push_str(",\"module\":");
        push_json_string(&mut line, &recipe.module);
        line.push_str(",\"allow\":");
        push_json_str_list(&mut line, &recipe.allow);
        line.push_str(",\"exports\":");
        push_json_str_list(&mut line, &recipe.exports);
        line.push_str(&format!(
            ",\"passed\":{},\"failed\":0,\"stopped\":0,\"verdict\":\"pass\"}}\n\
             {{\"record\":\"totals\",\"errors\":0,\"dropped\":0,\"status\":0}}\n",
            totals.passed
        ));
        if output.write_all(line.as_bytes()).is_err() {
            return 1;
        }
    } else {
        let _ = writeln!(
            output,
            "recipe {} ({}) passed: {} checks passed ({} exports verified, allow = {})",
            recipe.name,
            recipe.module,
            totals.passed,
            recipe.exports.len(),
            format_allow_toml(&recipe.allow)
        );
    }
    0
}
