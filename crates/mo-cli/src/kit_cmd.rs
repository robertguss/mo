use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use mo_check::is_capability_name;
use mo_def::limits::{MO_LIMIT_FILE_SIZE, MO_LIMIT_FILES, MO_LIMIT_MANIFEST_SIZE};
use mo_service::binary::push_json_string;

use crate::cli::{Cli, Command};
use crate::fs_util::{bytes_to_path, write_atomic_file};
use crate::render::write_version;

include!(concat!(env!("OUT_DIR"), "/embedded_kits.rs"));

struct LoadedKitFile {
    name: String,
    content: String,
}

struct LoadedKit {
    name: String,
    summary: String,
    requires: Vec<String>,
    capabilities: Vec<String>,
    files: Vec<LoadedKitFile>,
    source_label: String,
}

fn embedded_to_loaded(kit: &EmbeddedKit) -> LoadedKit {
    LoadedKit {
        name: kit.name.to_string(),
        summary: kit.summary.to_string(),
        requires: kit.requires.iter().map(|s| (*s).to_string()).collect(),
        capabilities: kit.capabilities.iter().map(|s| (*s).to_string()).collect(),
        files: kit
            .files
            .iter()
            .map(|f| LoadedKitFile {
                name: f.name.to_string(),
                content: f.content.to_string(),
            })
            .collect(),
        source_label: "embedded".to_string(),
    }
}

fn valid_kit_file_name(name: &str) -> bool {
    name.len() > 3
        && name.ends_with(".mo")
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn valid_kit_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn load_local_kit(dir: &Path) -> Result<LoadedKit, String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("cannot access kit directory '{}': {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "'{}' must be a regular directory, not a symbolic link",
            dir.display()
        ));
    }
    let manifest_path = dir.join("kit.toml");
    let m_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|e| format!("missing kit.toml in '{}': {e}", dir.display()))?;
    if m_meta.file_type().is_symlink() || !m_meta.is_file() {
        return Err("kit.toml must be a regular file".to_string());
    }
    if m_meta.len() > MO_LIMIT_MANIFEST_SIZE {
        return Err("kit.toml exceeds manifest size limit".to_string());
    }
    let mut raw_bytes = Vec::new();
    fs::File::open(&manifest_path)
        .map_err(|e| format!("cannot read '{}': {e}", manifest_path.display()))?
        .take(MO_LIMIT_MANIFEST_SIZE + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| format!("cannot read '{}': {e}", manifest_path.display()))?;
    if raw_bytes.len() as u64 > MO_LIMIT_MANIFEST_SIZE {
        return Err("kit.toml exceeds manifest size limit".to_string());
    }
    let doc = mo_base::parse_toml_bytes(&raw_bytes).map_err(|e| match e {
        mo_base::TomlError::ForbiddenExecKey(key) => {
            format!("key '{key}' is forbidden in kit.toml (Layer 0: zero build-time execution)")
        }
        mo_base::TomlError::InvalidUtf8 => {
            format!("'{}' is not valid UTF-8", manifest_path.display())
        }
        mo_base::TomlError::KeyOutsideSection => {
            "kit.toml keys must appear under [kit]".to_string()
        }
        other => format!("kit.toml: {other}"),
    })?;
    let mut name = None;
    let mut summary = None;
    let mut requires = Vec::new();
    let mut capabilities = Vec::new();
    let mut file_names = Vec::new();

    for section in &doc.sections {
        if section.name != "kit" {
            return Err(format!(
                "unsupported section '[{}]' in kit.toml (only [kit] is permitted)",
                section.name
            ));
        }
        for (key, val) in &section.entries {
            match key.as_str() {
                "name" => {
                    name = Some(
                        val.as_str()
                            .ok_or_else(|| {
                                "expected quoted string for 'name' in kit.toml".to_string()
                            })?
                            .to_string(),
                    );
                }
                "summary" => {
                    summary = Some(
                        val.as_str()
                            .ok_or_else(|| {
                                "expected quoted string for 'summary' in kit.toml".to_string()
                            })?
                            .to_string(),
                    );
                }
                "requires" => {
                    requires = val
                        .as_array()
                        .ok_or_else(|| "expected list for 'requires' in kit.toml".to_string())?
                        .to_vec();
                }
                "capabilities" => {
                    capabilities = val
                        .as_array()
                        .ok_or_else(|| "expected list for 'capabilities' in kit.toml".to_string())?
                        .to_vec();
                }
                "files" => {
                    file_names = val
                        .as_array()
                        .ok_or_else(|| "expected list for 'files' in kit.toml".to_string())?
                        .to_vec();
                }
                other => return Err(format!("unknown key '{other}' in kit.toml")),
            }
        }
    }

    let name = name.ok_or_else(|| "kit.toml is missing name".to_string())?;
    if !valid_kit_name(&name) {
        return Err(format!(
            "invalid kit name '{name}' (use lowercase letters, digits, and hyphens)"
        ));
    }
    let summary = summary.ok_or_else(|| "kit.toml is missing summary".to_string())?;
    for req in &requires {
        if !valid_kit_name(req) {
            return Err(format!("invalid required kit name '{req}' in kit.toml"));
        }
    }
    for cap in &capabilities {
        if !is_capability_name(cap) {
            return Err(format!("unknown capability '{cap}' in kit.toml"));
        }
    }
    if file_names.is_empty() || file_names.len() as u64 > MO_LIMIT_FILES {
        return Err("kit.toml must list between 1 and 4096 .mo files".to_string());
    }

    let mut seen_files = HashSet::with_capacity(file_names.len());
    let mut files = Vec::with_capacity(file_names.len());
    for file_name in file_names {
        if !valid_kit_file_name(&file_name) {
            return Err(format!(
                "invalid kit file '{file_name}' (must be a plain .mo filename without path separators)"
            ));
        }
        if !seen_files.insert(file_name.clone()) {
            return Err(format!("duplicate kit file '{file_name}' in kit.toml"));
        }
        let full = dir.join(&file_name);
        let f_meta = fs::symlink_metadata(&full)
            .map_err(|e| format!("missing kit file '{file_name}': {e}"))?;
        if f_meta.file_type().is_symlink() || !f_meta.is_file() {
            return Err(format!(
                "kit file '{file_name}' must be a regular file, not a symbolic link"
            ));
        }
        if f_meta.len() > MO_LIMIT_FILE_SIZE {
            return Err(format!("kit file '{file_name}' exceeds file size limit"));
        }
        let mut buf = Vec::new();
        fs::File::open(&full)
            .map_err(|e| format!("cannot read kit file '{file_name}': {e}"))?
            .take(MO_LIMIT_FILE_SIZE + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("cannot read kit file '{file_name}': {e}"))?;
        if buf.len() as u64 > MO_LIMIT_FILE_SIZE {
            return Err(format!("kit file '{file_name}' exceeds file size limit"));
        }
        let content = String::from_utf8(buf)
            .map_err(|_| format!("kit file '{file_name}' is not valid UTF-8"))?;
        files.push(LoadedKitFile {
            name: file_name,
            content,
        });
    }

    Ok(LoadedKit {
        name,
        summary,
        requires,
        capabilities,
        files,
        source_label: dir.display().to_string(),
    })
}

fn find_embedded_kit(name: &str) -> Result<LoadedKit, String> {
    EMBEDDED_KITS
        .iter()
        .find(|k| k.name == name)
        .map(embedded_to_loaded)
        .ok_or_else(|| {
            let names: Vec<&str> = EMBEDDED_KITS.iter().map(|k| k.name).collect();
            format!(
                "unknown kit '{name}' (available kits: {})",
                names.join(", ")
            )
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

fn push_kit_json(out: &mut String, kit: &LoadedKit) {
    out.push_str("{\"name\":");
    push_json_string(out, &kit.name);
    out.push_str(",\"summary\":");
    push_json_string(out, &kit.summary);
    out.push_str(",\"source\":");
    push_json_string(out, &kit.source_label);
    out.push_str(",\"requires\":");
    push_json_str_list(out, &kit.requires);
    out.push_str(",\"capabilities\":");
    push_json_str_list(out, &kit.capabilities);
    out.push_str(",\"files\":[");
    for (i, f) in kit.files.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(out, &f.name);
    }
    out.push_str("]}");
}

fn fail_kit_status(
    cli: &Cli,
    status: i32,
    message: &str,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    if cli.json {
        let _ = write_version(output, Command::Kit);
        let mut line = String::from("{\"record\":\"error\",\"message\":");
        push_json_string(&mut line, message);
        line.push_str(&format!(
            "}}\n{{\"record\":\"totals\",\"errors\":1,\"dropped\":0,\"status\":{status}}}\n"
        ));
        let _ = output.write_all(line.as_bytes());
    } else {
        let _ = writeln!(errors, "mo kit: {message}");
    }
    status
}

fn fail_kit(cli: &Cli, message: &str, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    fail_kit_status(cli, 1, message, output, errors)
}

fn fail_kit_usage(cli: &Cli, message: &str, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    fail_kit_status(cli, 2, message, output, errors)
}

pub fn run_kit(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let sub = cli
        .files
        .first()
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    match sub {
        "list" => run_list(cli, output, errors),
        "show" => run_show(cli, output, errors),
        "add" => run_add(cli, output, errors),
        _ => fail_kit_usage(
            cli,
            "usage: mo kit <list | show <name> | add <name...> [--dir PATH] [--from DIR] [--dry-run] [--force]>",
            output,
            errors,
        ),
    }
}

fn run_list(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    if cli.files.len() > 1
        || cli.kit.from.is_some()
        || cli.kit.dir.is_some()
        || cli.dry_run
        || cli.kit.force
    {
        return fail_kit_usage(cli, "mo kit list accepts only --json", output, errors);
    }
    let kits: Vec<LoadedKit> = EMBEDDED_KITS.iter().map(embedded_to_loaded).collect();
    if cli.json {
        let _ = write_version(output, Command::Kit);
        let mut line = String::from("{\"record\":\"kit-list\",\"kits\":[");
        for (i, kit) in kits.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            push_kit_json(&mut line, kit);
        }
        line.push_str("]}\n{\"record\":\"totals\",\"errors\":0,\"dropped\":0,\"status\":0}\n");
        if output.write_all(line.as_bytes()).is_err() {
            return 1;
        }
    } else {
        for kit in &kits {
            let _ = writeln!(
                output,
                "{:<14} {} ({} files)",
                kit.name,
                kit.summary,
                kit.files.len()
            );
        }
    }
    0
}

fn resolve_target_kit(cli: &Cli) -> Result<LoadedKit, (i32, String)> {
    let name_arg = cli
        .files
        .get(1)
        .map(|b| {
            std::str::from_utf8(b).map_err(|_| (2, "kit name must be valid UTF-8".to_string()))
        })
        .transpose()?;
    match (&cli.kit.from, name_arg) {
        (Some(_), Some(_)) => Err((
            2,
            "pass either a kit name or --from DIR, not both".to_string(),
        )),
        (None, None) => Err((2, "specify a kit name or --from DIR".to_string())),
        (Some(from_bytes), None) => load_local_kit(&bytes_to_path(from_bytes)).map_err(|e| (1, e)),
        (None, Some(name)) => find_embedded_kit(name).map_err(|e| (1, e)),
    }
}

fn run_show(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    if cli.kit.dir.is_some() || cli.dry_run || cli.kit.force {
        return fail_kit_usage(
            cli,
            "mo kit show accepts only a kit name or --from DIR and --json",
            output,
            errors,
        );
    }
    let kit = match resolve_target_kit(cli) {
        Ok(k) => k,
        Err((status, msg)) => return fail_kit_status(cli, status, &msg, output, errors),
    };
    if cli.json {
        let _ = write_version(output, Command::Kit);
        let mut line = String::from("{\"record\":\"kit-show\",\"kit\":");
        push_kit_json(&mut line, &kit);
        line.push_str("}\n{\"record\":\"totals\",\"errors\":0,\"dropped\":0,\"status\":0}\n");
        if output.write_all(line.as_bytes()).is_err() {
            return 1;
        }
    } else {
        let _ = writeln!(output, "kit:          {}", kit.name);
        let _ = writeln!(output, "summary:      {}", kit.summary);
        let _ = writeln!(output, "source:       {}", kit.source_label);
        if !kit.requires.is_empty() {
            let _ = writeln!(output, "requires:     {}", kit.requires.join(", "));
        }
        if !kit.capabilities.is_empty() {
            let _ = writeln!(output, "capabilities: {}", kit.capabilities.join(", "));
        }
        let _ = writeln!(output, "files:");
        for f in &kit.files {
            let lines = f.content.lines().count();
            let _ = writeln!(
                output,
                "  {} ({lines} lines, {} bytes)",
                f.name,
                f.content.len()
            );
        }
    }
    0
}

fn resolve_kit_graph(
    roots: Vec<LoadedKit>,
) -> Result<(Vec<LoadedKit>, HashSet<String>), (i32, String)> {
    let explicit: HashSet<String> = roots.iter().map(|k| k.name.clone()).collect();
    let mut ordered = Vec::new();
    let mut visited = HashSet::new();
    let mut visiting = HashSet::new();

    fn visit(
        kit: LoadedKit,
        visited: &mut HashSet<String>,
        visiting: &mut HashSet<String>,
        ordered: &mut Vec<LoadedKit>,
    ) -> Result<(), (i32, String)> {
        if visited.contains(&kit.name) {
            return Ok(());
        }
        if !visiting.insert(kit.name.clone()) {
            return Err((1, format!("cyclic kit dependency involving '{}'", kit.name)));
        }
        for req in &kit.requires {
            if !visited.contains(req) {
                let dep = find_embedded_kit(req).map_err(|e| (1, e))?;
                visit(dep, visited, visiting, ordered)?;
            }
        }
        visiting.remove(&kit.name);
        visited.insert(kit.name.clone());
        ordered.push(kit);
        Ok(())
    }

    for kit in roots {
        visit(kit, &mut visited, &mut visiting, &mut ordered)?;
    }
    Ok((ordered, explicit))
}

fn resolve_add_kits(cli: &Cli) -> Result<(Vec<LoadedKit>, HashSet<String>), (i32, String)> {
    let name_args: Vec<&str> = cli
        .files
        .iter()
        .skip(1)
        .map(|b| {
            std::str::from_utf8(b).map_err(|_| (2, "kit name must be valid UTF-8".to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let roots = match (&cli.kit.from, name_args.is_empty()) {
        (Some(_), false) => {
            return Err((
                2,
                "pass either kit name(s) or --from DIR, not both".to_string(),
            ));
        }
        (None, true) => return Err((2, "specify a kit name or --from DIR".to_string())),
        (Some(from_bytes), true) => {
            vec![load_local_kit(&bytes_to_path(from_bytes)).map_err(|e| (1, e))?]
        }
        (None, false) => {
            let mut loaded = Vec::with_capacity(name_args.len());
            for name in name_args {
                loaded.push(find_embedded_kit(name).map_err(|e| (1, e))?);
            }
            loaded
        }
    };
    resolve_kit_graph(roots)
}

fn run_add(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let (resolved_kits, explicit_names) = match resolve_add_kits(cli) {
        Ok(k) => k,
        Err((status, msg)) => return fail_kit_status(cli, status, &msg, output, errors),
    };
    let dest_dir = cli
        .kit
        .dir
        .as_deref()
        .map(|b| bytes_to_path(b).into_owned())
        .unwrap_or_else(|| Path::new(".").to_path_buf());

    if let Ok(link_meta) = fs::symlink_metadata(&dest_dir) {
        match fs::metadata(&dest_dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return fail_kit(
                    cli,
                    &format!("destination '{}' is not a directory", dest_dir.display()),
                    output,
                    errors,
                );
            }
            Err(_) if link_meta.file_type().is_symlink() => {
                return fail_kit(
                    cli,
                    &format!(
                        "destination '{}' is a broken symbolic link",
                        dest_dir.display()
                    ),
                    output,
                    errors,
                );
            }
            Err(e) => {
                return fail_kit(
                    cli,
                    &format!("cannot inspect '{}': {e}", dest_dir.display()),
                    output,
                    errors,
                );
            }
        }
    }

    let mut kits_to_install = Vec::with_capacity(resolved_kits.len());
    let mut unsafe_targets = Vec::new();
    let mut conflicts = Vec::new();
    let mut duplicate_files = Vec::new();
    let mut planned_files = HashSet::new();

    for kit in resolved_kits {
        let is_explicit = explicit_names.contains(&kit.name);
        let mut kit_existing = Vec::new();
        let mut kit_unsafe = Vec::new();
        for f in &kit.files {
            let target = dest_dir.join(&f.name);
            if let Ok(meta) = fs::symlink_metadata(&target) {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    kit_unsafe.push(target.display().to_string());
                } else {
                    kit_existing.push(target.display().to_string());
                }
            }
        }
        if !kit_unsafe.is_empty() {
            unsafe_targets.extend(kit_unsafe);
            continue;
        }
        if !is_explicit && !cli.kit.force && kit_existing.len() == kit.files.len() {
            continue;
        }
        conflicts.extend(kit_existing);
        for f in &kit.files {
            if !planned_files.insert(f.name.clone()) {
                duplicate_files.push(f.name.clone());
            }
        }
        kits_to_install.push(kit);
    }

    if !unsafe_targets.is_empty() {
        return fail_kit(
            cli,
            &format!(
                "refusing to overwrite symbolic link or non-regular target(s): {}",
                unsafe_targets.join(", ")
            ),
            output,
            errors,
        );
    }
    if !duplicate_files.is_empty() {
        return fail_kit(
            cli,
            &format!(
                "refusing to install kits with conflicting file name(s): {}",
                duplicate_files.join(", ")
            ),
            output,
            errors,
        );
    }
    if !conflicts.is_empty() && !cli.kit.force {
        return fail_kit(
            cli,
            &format!(
                "refusing to overwrite existing file(s) without --force: {}",
                conflicts.join(", ")
            ),
            output,
            errors,
        );
    }

    let mut per_kit_written: Vec<(&LoadedKit, Vec<String>)> =
        Vec::with_capacity(kits_to_install.len());
    if !cli.dry_run {
        if let Err(e) = fs::create_dir_all(&dest_dir) {
            return fail_kit(
                cli,
                &format!("cannot create '{}': {e}", dest_dir.display()),
                output,
                errors,
            );
        }
        let dir_bytes = dest_dir.as_os_str().as_encoded_bytes();
        for kit in &kits_to_install {
            let mut written_paths = Vec::with_capacity(kit.files.len());
            for f in &kit.files {
                let target = dest_dir.join(&f.name);
                let write_res = if cli.kit.force {
                    write_atomic_file(
                        dir_bytes,
                        &f.name,
                        target.as_os_str().as_encoded_bytes(),
                        f.content.as_bytes(),
                        0o644,
                    )
                } else {
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)
                        .and_then(|mut file| file.write_all(f.content.as_bytes()))
                        .map_err(|e| e.to_string())
                };
                if let Err(e) = write_res {
                    return fail_kit(
                        cli,
                        &format!("cannot write '{}': {e}", target.display()),
                        output,
                        errors,
                    );
                }
                written_paths.push(target.display().to_string());
            }
            per_kit_written.push((kit, written_paths));
        }
    } else {
        for kit in &kits_to_install {
            let written_paths: Vec<String> = kit
                .files
                .iter()
                .map(|f| dest_dir.join(&f.name).display().to_string())
                .collect();
            per_kit_written.push((kit, written_paths));
        }
    }

    if cli.json {
        let _ = write_version(output, Command::Kit);
        let mut line = String::new();
        for (kit, written_paths) in &per_kit_written {
            line.push_str("{\"record\":\"kit-add\",\"kit\":");
            push_json_string(&mut line, &kit.name);
            line.push_str(",\"dir\":");
            push_json_string(&mut line, &dest_dir.display().to_string());
            line.push_str(",\"dry_run\":");
            line.push_str(if cli.dry_run { "true" } else { "false" });
            line.push_str(",\"requires\":");
            push_json_str_list(&mut line, &kit.requires);
            line.push_str(",\"files\":");
            push_json_str_list(&mut line, written_paths);
            line.push_str("}\n");
        }
        line.push_str("{\"record\":\"totals\",\"errors\":0,\"dropped\":0,\"status\":0}\n");
        if output.write_all(line.as_bytes()).is_err() {
            return 1;
        }
    } else {
        let verb = if cli.dry_run { "would copy" } else { "added" };
        for (kit, written_paths) in &per_kit_written {
            let _ = writeln!(
                output,
                "{verb} kit {} ({} files) into {}",
                kit.name,
                written_paths.len(),
                dest_dir.display()
            );
            for p in written_paths {
                let _ = writeln!(output, "  {p}");
            }
            if !kit.requires.is_empty() {
                let _ = writeln!(
                    output,
                    "note: kit '{}' uses modules from: {}",
                    kit.name,
                    kit.requires.join(", ")
                );
            }
        }
    }
    0
}
