use std::collections::HashMap;
use std::path::{Path, PathBuf};

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_bytecode::load as load_bytecode;
use mo_check::{
    CheckedFuncId, CheckedProgram, LibraryMode, LoadOptions, check_migration_entry_for_actor,
    check_program, default_embedded_library, default_library_root, find_durable_actor,
    load_bundle_with_library, load_bundle_with_library_and_extra_modules,
    load_program_bytes_with_extra_modules, migration_module_name,
};
use mo_codegen::compile_services;
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_UPGRADE_RESTART_HEAP, MO_LIMIT_UPGRADE_RESTART_WORK,
};
use mo_lower::{lower_query, lower_services};
use mo_vm::{Image, Limits};

use crate::binary::bundle::{BundleFile, read_bundle, valid_bundle_path, write_bundle};
use crate::binary::compile_context::{
    CompileFile, read_compile_context, read_compile_metadata, write_compile_context,
};
use crate::binary::sha256_bytes;
use crate::store::programs::StoredProgram;
use crate::store_path::inspect_bundle_actor_records;

use super::types::{MetadataError, build_compile_metadata_for, generate_upgrade_old_sources_for};

pub fn bundle_from_path(
    entry_path: &[u8],
    library: Option<&Path>,
    allow_upgrade_old: bool,
    diags: &mut DiagBag,
    sources: &mut SourceMap,
) -> Option<(Vec<u8>, [u8; 32])> {
    bundle_from_path_opts(
        entry_path,
        library,
        allow_upgrade_old,
        true,
        None,
        diags,
        sources,
    )
}

pub fn bundle_from_path_opts(
    entry_path: &[u8],
    library: Option<&Path>,
    allow_upgrade_old: bool,
    require_service: bool,
    migration: Option<&str>,
    diags: &mut DiagBag,
    sources: &mut SourceMap,
) -> Option<(Vec<u8>, [u8; 32])> {
    let lib_mode = match library {
        Some(dir) => LibraryMode::Directory(dir.to_path_buf()),
        None => LibraryMode::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        },
    };
    let opts = LoadOptions {
        library: lib_mode,
        upgrade: allow_upgrade_old,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };
    let extra_mods: Vec<&str> = migration
        .filter(|m| !m.is_empty())
        .and_then(migration_module_name)
        .into_iter()
        .collect();
    let set =
        load_program_bytes_with_extra_modules(sources, entry_path, &opts, &extra_mods, diags)?;
    if diags.has_any() {
        return None;
    }

    bundle_from_loaded_program(&set, sources, allow_upgrade_old, require_service, diags)
}

pub fn bundle_from_loaded_program(
    set: &mo_check::load::ModuleSet,
    sources: &SourceMap,
    allow_upgrade_old: bool,
    require_service: bool,
    diags: &mut DiagBag,
) -> Option<(Vec<u8>, [u8; 32])> {
    let entry_file_idx = set.modules[0].file;
    let entry_str = sources.get(entry_file_idx)?.path_lossy().into_owned();
    let entry_dir = Path::new(&entry_str)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    if require_service {
        let entry_span = set.modules[0].syntax.span;
        let has_durable_actor = set.modules.iter().filter(|m| !m.library).any(|m| {
            let root = m.syntax.tree.node(m.syntax.root);
            let Some(items_id) = root.children.get(1).copied().flatten() else {
                return false;
            };
            m.syntax
                .tree
                .node(items_id)
                .children
                .iter()
                .flatten()
                .any(|&ch| m.syntax.tree.node(ch).kind == mo_syntax::SyntaxKind::Actor)
        });
        if !has_durable_actor {
            let _ = diags.push(
                Diagnostic::new(
                    ErrorCode::ToolServiceStart,
                    entry_span,
                    "this program has no durable actor to start",
                )
                .with_primary_text("a durable actor block declares one (reference 11.7)"),
            );
            return None;
        }
    }

    for (idx, m) in set.modules.iter().enumerate() {
        if m.library {
            continue;
        }
        let is_reserved = m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld.");
        if is_reserved && (idx == 0 || !allow_upgrade_old) {
            let _ = diags.push(Diagnostic::new(
                ErrorCode::UpgradeBundleFormat,
                Span::NONE,
                "candidate declares the reserved UpgradeOld namespace",
            ));
            return None;
        }
    }

    let mut files: Vec<BundleFile> = Vec::new();
    let mut entry_rel = String::new();
    if set.manifests.is_empty() {
        for (idx, m) in set.modules.iter().enumerate() {
            if m.library || m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld.") {
                continue;
            }
            let sf = sources.get(m.file)?;
            let sf_path = sf.path_lossy();
            let rel = relative_bundle_path(&entry_dir, Path::new(sf_path.as_ref()))?;
            if !valid_bundle_path(&rel) {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::UpgradeBundleFormat,
                    Span::NONE,
                    format!("source file path `{rel}` cannot be stored in a bundle"),
                ));
                return None;
            }
            if idx == 0 {
                entry_rel = rel.clone();
            }
            if !files.iter().any(|f| f.path == rel) {
                files.push(BundleFile {
                    path: rel,
                    content: sf.bytes().to_vec(),
                });
            }
        }
    } else {
        let bundle_root =
            PathBuf::from(String::from_utf8_lossy(&set.packages[0].real_dir).as_ref());
        let mut pkg_virtual_dirs: Vec<String> = vec![String::new(); set.packages.len()];
        pkg_virtual_dirs[0] = ".mo/bundle-root".to_string();
        let mut used_packages = vec![false; set.packages.len()];
        used_packages[0] = true;
        for (p, dir_slot) in pkg_virtual_dirs.iter_mut().enumerate().skip(1) {
            let slug_src = set.packages[p]
                .name
                .as_deref()
                .unwrap_or(&set.packages[p].prefix);
            let slug = sanitize_bundle_slug(slug_src);
            *dir_slot = format!(".mo/bundle-deps/p{p}-{slug}");
        }

        for (idx, m) in set.modules.iter().enumerate() {
            if m.library || m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld.") {
                continue;
            }
            let sf = sources.get(m.file)?;
            let sf_path = PathBuf::from(sf.path_lossy().as_ref());
            let p = m.package.unwrap_or(0);
            used_packages[p] = true;
            let pkg_real = if p == 0 {
                bundle_root.clone()
            } else {
                PathBuf::from(String::from_utf8_lossy(&set.packages[p].real_dir).as_ref())
            };
            let inner = relative_bundle_path(&pkg_real, &sf_path)?;
            let rel = format!("{}/{inner}", pkg_virtual_dirs[p]);
            if !valid_bundle_path(&rel) {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::UpgradeBundleFormat,
                    Span::NONE,
                    format!("source file path `{rel}` cannot be stored in a bundle"),
                ));
                return None;
            }
            if idx == 0 {
                entry_rel = rel.clone();
            }
            if !files.iter().any(|f| f.path == rel) {
                files.push(BundleFile {
                    path: rel,
                    content: sf.bytes().to_vec(),
                });
            }
        }

        let source_packages = used_packages.clone();
        loop {
            let mut changed = false;
            for (p, pkg) in set.packages.iter().enumerate() {
                if !used_packages[p] && pkg.deps.iter().any(|dep| used_packages[dep.target]) {
                    used_packages[p] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for (p, pkg) in set.packages.iter().enumerate() {
            if !used_packages[p] {
                continue;
            }
            let mut toml_text = String::new();
            if p != 0 || pkg.name.is_some() {
                toml_text.push_str("[package]\n");
                if let Some(ref name) = pkg.name {
                    toml_text.push_str("name = \"");
                    push_toml_escaped(&mut toml_text, name);
                    toml_text.push_str("\"\n");
                }
                if let Some(ref version) = pkg.version {
                    toml_text.push_str("version = \"");
                    push_toml_escaped(&mut toml_text, version);
                    toml_text.push_str("\"\n");
                }
                if p != 0 {
                    toml_text.push_str("bundle-prefix = \"");
                    push_toml_escaped(&mut toml_text, &pkg.prefix);
                    toml_text.push_str("\"\n");
                    if let Some(allow) = &pkg.allow {
                        toml_text.push_str("bundle-allow = \"");
                        push_toml_escaped(&mut toml_text, &allow.join(","));
                        toml_text.push_str("\"\n");
                    }
                }
            }
            if pkg.deps.iter().any(|dep| used_packages[dep.target]) {
                toml_text.push_str("[dependencies]\n");
                for dep in pkg.deps.iter().filter(|dep| used_packages[dep.target]) {
                    let target_dir = &pkg_virtual_dirs[dep.target];
                    let tail = target_dir.strip_prefix(".mo/bundle-deps/")?;
                    let rel_path = if p == 0 {
                        format!("../bundle-deps/{tail}")
                    } else {
                        format!("../{tail}")
                    };
                    toml_text.push_str(&dep.key);
                    toml_text.push_str(" = { path = \"");
                    push_toml_escaped(&mut toml_text, &rel_path);
                    toml_text.push('"');
                    if source_packages[dep.target]
                        && let Some(ref src_rel) = set.packages[dep.target].src
                    {
                        toml_text.push_str(", src = \"");
                        push_toml_escaped(&mut toml_text, src_rel);
                        toml_text.push('"');
                    }
                    if let Some(ref allow) = dep.allow {
                        toml_text.push_str(", allow = [");
                        for (ci, cap) in allow.iter().enumerate() {
                            if ci > 0 {
                                toml_text.push_str(", ");
                            }
                            toml_text.push('"');
                            push_toml_escaped(&mut toml_text, cap);
                            toml_text.push('"');
                        }
                        toml_text.push(']');
                    }
                    toml_text.push_str(" }\n");
                }
            }
            let manifest_path = format!("{}/mo.toml", pkg_virtual_dirs[p]);
            if !valid_bundle_path(&manifest_path) {
                return None;
            }
            if !files.iter().any(|f| f.path == manifest_path) {
                files.push(BundleFile {
                    path: manifest_path,
                    content: toml_text.into_bytes(),
                });
            }
        }
    }

    if entry_rel.is_empty() {
        return None;
    }
    write_bundle(&entry_rel, &files).or_else(|| {
        let _ = diags.push(Diagnostic::new(
            ErrorCode::UpgradeBundleSize,
            Span::NONE,
            "source bundle exceeds its size limit",
        ));
        None
    })
}

fn sanitize_bundle_slug(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    if s.is_empty() { "dep".to_string() } else { s }
}

fn push_toml_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
}

fn relative_bundle_path(base: &Path, path: &Path) -> Option<String> {
    if let Ok(rel) = path.strip_prefix(base) {
        let s = rel.to_str()?;
        if !s.is_empty() {
            return Some(s.replace('\\', "/"));
        }
    }
    if let (Ok(cb), Ok(cp)) = (std::fs::canonicalize(base), std::fs::canonicalize(path))
        && let Ok(rel) = cp.strip_prefix(&cb)
    {
        let s = rel.to_str()?;
        if !s.is_empty() {
            return Some(s.replace('\\', "/"));
        }
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
}

pub struct CompiledBundle {
    pub wire: Vec<u8>,
    pub image: Image,
    pub service_idx: u32,
    pub program: StoredProgram,
    pub actor_contexts: HashMap<String, Vec<u8>>,
    pub schema_synthesized: bool,
}

pub struct CheckedBundleProgram {
    pub program: CheckedProgram,
    pub bundle_digest: [u8; 32],
    pub old_files: Vec<CompileFile>,
    pub selected_migration: Option<String>,
    pub is_retained: bool,
    pub schema_synthesized: bool,
}

pub fn check_bundle_program(
    bundle_bytes: &[u8],
    old_bundle_or_meta: Option<&[u8]>,
    migration: Option<&str>,
    existing_context: Option<&[u8]>,
    library: Option<&Path>,
    diags: &mut DiagBag,
    sources: &mut SourceMap,
) -> Option<CheckedBundleProgram> {
    check_bundle_program_for(
        bundle_bytes,
        old_bundle_or_meta,
        migration,
        existing_context,
        library,
        None,
        diags,
        sources,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "bundle check takes bundle, optional old bundle, migration, context, library, actor, and diagnostics"
)]
pub fn check_bundle_program_for(
    bundle_bytes: &[u8],
    old_bundle_or_meta: Option<&[u8]>,
    migration: Option<&str>,
    existing_context: Option<&[u8]>,
    library: Option<&Path>,
    actor: Option<&str>,
    diags: &mut DiagBag,
    sources: &mut SourceMap,
) -> Option<CheckedBundleProgram> {
    let parsed_bundle = match read_bundle(bundle_bytes) {
        Some(b) => b,
        None => {
            let _ = diags.push(Diagnostic::new(
                ErrorCode::UpgradeBundleFormat,
                Span::NONE,
                "source bundle is malformed or unreadable",
            ));
            return None;
        }
    };

    let lib_mode = match library {
        Some(dir) => LibraryMode::Directory(dir.to_path_buf()),
        None => LibraryMode::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        },
    };

    let mut old_files: Vec<CompileFile> = Vec::new();
    let mut retained_migration: Option<String> = None;
    let mut schema_synthesized = false;

    if let Some(old_raw) = old_bundle_or_meta {
        if old_raw.starts_with(b"MOCS\x01") {
            let meta = read_compile_metadata(old_raw)?;
            if meta.types.is_empty() {
                let mut saved = Vec::with_capacity(9 + meta.schema.len());
                saved.extend_from_slice(b"MOSV\x01");
                saved.extend_from_slice(&(meta.schema.len() as u32).to_le_bytes());
                saved.extend_from_slice(&meta.schema);
                old_files = super::schema::synthesize_schema_sources(&saved)?;
                schema_synthesized = true;
            } else {
                old_files = meta.types;
            }
        } else {
            let old_parsed = read_bundle(old_raw)?;
            let mut old_sources = SourceMap::new();
            let mut old_diags = DiagBag::new();
            if let Some(entry_f) = old_parsed.files.iter().find(|f| f.path == old_parsed.entry) {
                let _ = old_sources
                    .add_bytes(entry_f.path.as_bytes().to_vec(), entry_f.content.clone());
            }
            for f in &old_parsed.files {
                if f.path != old_parsed.entry {
                    let _ = old_sources.add_bytes(f.path.as_bytes().to_vec(), f.content.clone());
                }
            }
            if let Some(ctx_raw) = existing_context
                && let Some(ctx) = read_compile_context(ctx_raw)
            {
                for f in &ctx.files {
                    let _ = old_sources.add_bytes(f.path.as_bytes().to_vec(), f.source.clone());
                }
            }
            let old_opts = LoadOptions {
                library: lib_mode.clone(),
                upgrade: true,
                syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
            };
            let old_set = load_bundle_with_library(&mut old_sources, &old_opts, &mut old_diags)?;
            if old_diags.has_any() {
                return None;
            }
            let old_prog = check_program(Some(&old_sources), old_set, &mut old_diags)?;
            if old_diags.has_any() {
                return None;
            }
            let old_actor_idx = find_durable_actor(&old_prog, actor.map(str::as_bytes)).ok()?;
            old_files = generate_upgrade_old_sources_for(&old_prog, old_actor_idx)?;
        }
    } else if let Some(ctx_raw) = existing_context
        && let Some(ctx) = read_compile_context(ctx_raw)
    {
        old_files = ctx.files;
        if !ctx.migration.is_empty() {
            retained_migration = Some(ctx.migration);
        }
    }

    if let Some(entry_f) = parsed_bundle
        .files
        .iter()
        .find(|f| f.path == parsed_bundle.entry)
    {
        let _ = sources.add_bytes(entry_f.path.as_bytes().to_vec(), entry_f.content.clone());
    }
    for f in &parsed_bundle.files {
        if f.path != parsed_bundle.entry {
            let _ = sources.add_bytes(f.path.as_bytes().to_vec(), f.content.clone());
        }
    }
    let candidate_file_count = sources.len();
    for f in &old_files {
        let _ = sources.add_bytes(f.path.as_bytes().to_vec(), f.source.clone());
    }

    let opts = LoadOptions {
        library: lib_mode,
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };
    let effective_migration = migration
        .filter(|m| !m.is_empty())
        .or(retained_migration.as_deref());
    let extra_mods: Vec<&str> = effective_migration
        .and_then(migration_module_name)
        .into_iter()
        .collect();
    let set = load_bundle_with_library_and_extra_modules(sources, &opts, &extra_mods, diags)?;
    if diags.has_any() {
        return None;
    }
    for m in &set.modules {
        if m.syntax.span.file < candidate_file_count
            && (m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld."))
        {
            let _ = diags.push(Diagnostic::new(
                ErrorCode::UpgradeBundleFormat,
                Span::NONE,
                "candidate declares the reserved UpgradeOld namespace",
            ));
            return None;
        }
    }
    let program: CheckedProgram = check_program(Some(sources), set, diags)?;
    if diags.has_any() {
        return None;
    }

    let (selected_migration, is_retained) = match migration.filter(|m| !m.is_empty()) {
        Some(m) => (Some(m.to_string()), false),
        None => (retained_migration, true),
    };

    Some(CheckedBundleProgram {
        program,
        bundle_digest: parsed_bundle.digest,
        old_files,
        selected_migration,
        is_retained,
        schema_synthesized,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "bundle compilation takes bundle, optional old bundle, migration, context, library, identity, and diagnostics"
)]
pub fn compile_bundle(
    bundle_bytes: &[u8],
    old_bundle_or_meta: Option<&[u8]>,
    migration: Option<&str>,
    existing_context: Option<&[u8]>,
    library: Option<&Path>,
    build_digest: [u8; 32],
    diags: &mut DiagBag,
    sources: &mut SourceMap,
) -> Option<CompiledBundle> {
    compile_bundle_for(
        bundle_bytes,
        old_bundle_or_meta,
        migration,
        existing_context,
        library,
        build_digest,
        None,
        diags,
        sources,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "bundle compilation takes bundle, optional old bundle, migration, context, library, identity, actor, and diagnostics"
)]
pub fn compile_bundle_for(
    bundle_bytes: &[u8],
    old_bundle_or_meta: Option<&[u8]>,
    migration: Option<&str>,
    existing_context: Option<&[u8]>,
    library: Option<&Path>,
    build_digest: [u8; 32],
    actor: Option<&str>,
    diags: &mut DiagBag,
    sources: &mut SourceMap,
) -> Option<CompiledBundle> {
    let CheckedBundleProgram {
        mut program,
        bundle_digest,
        old_files,
        mut selected_migration,
        is_retained,
        schema_synthesized,
    } = check_bundle_program_for(
        bundle_bytes,
        old_bundle_or_meta,
        migration,
        existing_context,
        library,
        actor,
        diags,
        sources,
    )?;

    if is_retained && let Some(ref sel) = selected_migration {
        let present = program.functions.iter().any(|f| {
            let sym = program.interfaces.symbol(f.symbol);
            let mod_name = &program.modules.module(sym.module).name;
            sym.name == *sel
                || (sel.starts_with(mod_name.as_str())
                    && sel.as_bytes().get(mod_name.len()) == Some(&b'.')
                    && sel[mod_name.len() + 1..] == sym.name)
        });
        if !present {
            selected_migration = None;
        }
    }

    let mut migration_fn_id = None;
    if let Some(ref mig_name) = selected_migration {
        migration_fn_id = Some(validate_migration_entry(
            &mut program,
            mig_name,
            actor,
            diags,
        )?);
    }

    let lowered = match migration_fn_id {
        Some(fn_id) => lower_query(&program, Some(sources), fn_id, diags)?,
        None => lower_services(&program, Some(sources), diags)?,
    };
    if diags.has_any() {
        return None;
    }
    let services_opt = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    let wire = compile_services(&lowered.arena, &lowered.program, services_opt, diags)?;
    if diags.has_any() {
        return None;
    }

    let bc = match load_bytecode(&wire) {
        Ok(b) => b,
        Err(e) => {
            let _ = diags.push(Diagnostic::new(
                ErrorCode::ToolPipeline,
                Span::NONE,
                format!("compiled bytecode failed verification: {e}"),
            ));
            return None;
        }
    };
    let service_idx = match find_durable_actor(&program, actor.map(str::as_bytes)) {
        Ok(idx) if idx < bc.services.len() && mo_vm::is_actor_service(&bc, idx) => idx as u32,
        Ok(_) => {
            let _ = diags.push(
                Diagnostic::new(
                    ErrorCode::ToolServiceStart,
                    program.modules.modules[0].syntax.span,
                    "compiled bytecode missing matching durable actor service",
                )
                .with_primary_text("a durable actor block declares one (reference 11.7)"),
            );
            return None;
        }
        Err((msg, reason)) => {
            let _ = diags.push(
                Diagnostic::new(
                    ErrorCode::ToolServiceStart,
                    program.modules.modules[0].syntax.span,
                    msg,
                )
                .with_primary_text(reason),
            );
            return None;
        }
    };

    let init_limits = Limits {
        heap_size: MO_LIMIT_UPGRADE_RESTART_HEAP as usize,
        ..Limits::default()
    };
    let image = match Image::init_bounded(bc, init_limits, MO_LIMIT_UPGRADE_RESTART_WORK) {
        Ok(img) => img,
        Err(b) => {
            let raw = mo_vm::render_defect_raw(&b.0, &b.1);
            let _ = diags.push(Diagnostic::new(
                ErrorCode::UpgradeRecordedCompile,
                Span::NONE,
                format!("bug: {raw}"),
            ));
            return None;
        }
    };

    let meta_bytes = match build_compile_metadata_for(&program, &image, service_idx) {
        Ok(b) => b,
        Err(MetadataError::Timer { name, defect }) => {
            let _ = diags.push(Diagnostic::new(
                ErrorCode::UpgradeTimerInterval,
                Span::NONE,
                format!("mo serve: failure: {name}: service handler failed\nbug: {defect}"),
            ));
            return None;
        }
        Err(MetadataError::Other) => return None,
    };
    let parsed_meta = read_compile_metadata(&meta_bytes)?;
    let schema_digest = sha256_bytes(&parsed_meta.schema);

    let mig_str = selected_migration.as_deref().unwrap_or("");
    let (ctx_bytes, ctx_digest) = write_compile_context(mig_str, &old_files, Some(&meta_bytes))?;

    let declared_actors = inspect_bundle_actor_records(bundle_bytes)
        .map(|(_, pairs)| pairs)
        .unwrap_or_default();
    let mut actor_contexts = HashMap::new();
    for (idx, svc) in image.file().services.iter().enumerate() {
        if !mo_vm::is_actor_service(image.file(), idx) {
            continue;
        }
        let module = image
            .file()
            .modules
            .get(svc.module as usize)
            .map_or_else(String::new, |m| image.file().string(m.name).to_string());
        let actor_name = declared_actors
            .iter()
            .find(|(m, _)| m == &module)
            .map_or_else(|| module.clone(), |(_, n)| n.clone());
        let actor_ctx = if idx as u32 == service_idx {
            ctx_bytes.clone()
        } else {
            let peer_meta = match build_compile_metadata_for(&program, &image, idx as u32) {
                Ok(b) => b,
                Err(MetadataError::Timer { name, defect }) => {
                    let _ = diags.push(Diagnostic::new(
                        ErrorCode::UpgradeTimerInterval,
                        Span::NONE,
                        format!("mo serve: failure: {name}: service handler failed\nbug: {defect}"),
                    ));
                    return None;
                }
                Err(MetadataError::Other) => return None,
            };
            let (peer_ctx, _) = write_compile_context("", &old_files, Some(&peer_meta))?;
            peer_ctx
        };
        actor_contexts.insert(actor_name, actor_ctx);
    }

    let image_key = image.file().program_checksum ^ (u64::from(service_idx) << 32);
    let stored = StoredProgram {
        source: bundle_digest,
        build: build_digest,
        schema: schema_digest,
        context_digest: ctx_digest,
        image: image_key,
        ordinal: 0,
        bundle: bundle_bytes.to_vec(),
        context: ctx_bytes,
    };

    Some(CompiledBundle {
        wire,
        image,
        service_idx,
        program: stored,
        actor_contexts,
        schema_synthesized,
    })
}

pub fn validate_migration_entry(
    program: &mut CheckedProgram,
    mig_name: &str,
    actor: Option<&str>,
    diags: &mut DiagBag,
) -> Option<CheckedFuncId> {
    let old_state = program
        .modules
        .modules
        .iter()
        .position(|m| m.name == "UpgradeOld")
        .and_then(|midx| {
            let mid = mo_check::ModuleId(midx as u32);
            program.signatures.functions.iter().find_map(|sig| {
                if sig.function.module == mid
                    && program.interfaces.symbol(sig.function).name == "upgrade_input"
                {
                    let fn_ty = program.signatures.types.get(sig.ty?);
                    fn_ty.arguments.first().copied()
                } else {
                    None
                }
            })
        });
    let Some(old_state_ty) = old_state else {
        let _ = diags.push(Diagnostic::new(
            ErrorCode::UpgradeMigrationSignature,
            Span::NONE,
            "migration requires the previous program's UpgradeOld state type",
        ));
        return None;
    };
    let status = check_migration_entry_for_actor(
        program,
        mig_name.as_bytes(),
        old_state_ty,
        actor.map(str::as_bytes),
        diags,
    );
    match status {
        mo_check::QueryEntryStatus::Accepted(fn_id) if !diags.has_any() => Some(fn_id),
        _ => {
            if !diags.has_any() {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::UpgradeMigrationSignature,
                    Span::NONE,
                    format!(
                        "migration function `{mig_name}` was not found or has invalid signature"
                    ),
                ));
            }
            None
        }
    }
}

pub fn load_upgrade_test_program(
    candidate_path: &[u8],
    old_path: &Path,
    actor: Option<&str>,
    migration: Option<&str>,
    library: Option<&Path>,
    sources: &mut SourceMap,
    diags: &mut DiagBag,
) -> Option<CheckedProgram> {
    let is_folder = std::fs::metadata(old_path).is_ok_and(|m| m.is_dir());
    let (old_bundle, old_ctx) = if is_folder {
        let old_sqlite = match crate::store_path::resolve_offline_actor_store(old_path, actor) {
            Ok(p) => p,
            Err(msg) => {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::UpgradeSourceMismatch,
                    Span::NONE,
                    msg,
                ));
                return None;
            }
        };
        let folder_str = old_path.to_string_lossy();
        match crate::store::history::read_program_from_file(&old_sqlite) {
            Ok(Some(p)) => (p.bundle, Some(p.context)),
            Ok(None) => {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::UpgradeSourceMismatch,
                    Span::NONE,
                    "this folder has no recorded program",
                ));
                return None;
            }
            Err(status) => {
                let code = if status == crate::store::history::FolderStatus::Owned {
                    ErrorCode::UpgradeBusy
                } else {
                    ErrorCode::UpgradeInvalidValue
                };
                let _ = diags.push(Diagnostic::new(
                    code,
                    Span::NONE,
                    crate::history::folder_error_message(&folder_str, status, 0),
                ));
                return None;
            }
        }
    } else {
        let mut old_sources = SourceMap::new();
        let raw = old_path.as_os_str().as_encoded_bytes();
        let (b, _) =
            bundle_from_path_opts(raw, library, false, false, None, diags, &mut old_sources)?;
        (b, None)
    };

    let mut cand_sources = SourceMap::new();
    let (cand_bundle, _) = bundle_from_path_opts(
        candidate_path,
        library,
        true,
        false,
        migration,
        diags,
        &mut cand_sources,
    )?;
    let mut checked = check_bundle_program_for(
        &cand_bundle,
        Some(&old_bundle),
        migration,
        old_ctx.as_deref(),
        library,
        actor,
        diags,
        sources,
    )?;
    if let Some(mig_name) = checked.selected_migration.as_deref() {
        validate_migration_entry(&mut checked.program, mig_name, actor, diags)?;
    }
    Some(checked.program)
}
