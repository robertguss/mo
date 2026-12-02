//! Durable actor SQLite store layout resolution (`<data>/service.sqlite` vs
//! `<data>/actors/<ActorName>.sqlite`), directory hardening (`0700` dir, `0600` file,
//! symlink rejection), and offline `--actor NAME` discovery.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use mo_base::{DiagBag, SourceMap};
use mo_syntax::{SyntaxKind, parse_module};

use crate::binary::bundle::read_bundle;
use crate::store::history::read_program_from_file;

/// Validates an actor selector passed via `--actor` or `?actor=` to prevent path traversal.
pub fn validate_actor_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("invalid durable actor name `{name}`"));
    }
    Ok(())
}

/// Ensures `dir` exists as a non-symlink directory with private mode `0o700` on Unix.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "actor store folder {} is a symlink or not a directory",
                dir.display()
            ));
        }
    } else {
        #[cfg(unix)]
        {
            let prev = rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o077));
            let res = std::fs::create_dir_all(dir);
            let _ = rustix::process::umask(prev);
            res.map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        }
    }

    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("could not inspect {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "actor store folder {} is a symlink or not a directory",
            dir.display()
        ));
    }
    #[cfg(unix)]
    rustix::fs::chmod(dir, rustix::fs::Mode::from_bits_truncate(0o700))
        .map_err(|e| format!("could not chmod {} to 0700: {e}", dir.display()))?;
    Ok(())
}

fn module_name_from_syntax(p: &mo_syntax::ModuleSyntax) -> String {
    let Some(hdr) = p.header.as_ref() else {
        return String::new();
    };
    let path_node = p.tree.node(hdr.path);
    let mut parts = Vec::with_capacity(path_node.children.len());
    for &ch in &path_node.children {
        if let Some(cid) = ch
            && let Some(bytes) = p.tree.node_text(cid)
            && let Ok(seg) = std::str::from_utf8(bytes)
        {
            parts.push(seg);
        }
    }
    parts.join(".")
}

fn inspect_bundle_actor_records(bundle_bytes: &[u8]) -> Option<(bool, Vec<(String, String)>)> {
    let parsed = read_bundle(bundle_bytes)?;
    let mut actors = Vec::new();
    let mut entry_has_api = false;
    for f in &parsed.files {
        if !f.path.ends_with(".mo") {
            continue;
        }
        let mut sources = SourceMap::new();
        let Ok(fid) = sources.add_bytes(f.path.as_bytes().to_vec(), f.content.clone()) else {
            continue;
        };
        let mut diags = DiagBag::new();
        let Some(p) = parse_module(&sources, fid, &mut diags) else {
            continue;
        };
        let root = p.tree.node(p.root);
        let mod_name = module_name_from_syntax(&p);
        let Some(items_id) = root.children.get(1).copied().flatten() else {
            continue;
        };
        let is_entry = f.path == parsed.entry;
        for ch in &p.tree.node(items_id).children {
            let Some(item) = *ch else {
                continue;
            };
            let node = p.tree.node(item);
            if node.kind == SyntaxKind::Api && is_entry {
                entry_has_api = true;
            } else if node.kind == SyntaxKind::Actor
                && node.children.get(2).copied().flatten().is_some()
                && let Some(name_nid) = node.children.first().copied().flatten()
                && let Some(name_bytes) = p.tree.node_text(name_nid)
                && let Ok(name) = std::str::from_utf8(name_bytes)
            {
                actors.push((mod_name.clone(), name.to_string()));
            }
        }
    }
    Some((entry_has_api, actors))
}

/// Extracts the declared `durable actor Name` names (and whether the entry module declares an
/// `api`) from a canonical `MOSB\x01` source bundle without running SQLite or writing disk state.
#[must_use]
pub fn inspect_bundle_actors(bundle_bytes: &[u8]) -> Option<(bool, Vec<String>)> {
    let (entry_has_api, pairs) = inspect_bundle_actor_records(bundle_bytes)?;
    Some((
        entry_has_api,
        pairs.into_iter().map(|(_, name)| name).collect(),
    ))
}

/// Resolves an actor selector (`Name` or `Module.Name`) in a bundle to its declaring module name.
#[must_use]
pub fn resolve_durable_actor_module(bundle_bytes: &[u8], actor: &str) -> Option<String> {
    let (_, pairs) = inspect_bundle_actor_records(bundle_bytes)?;
    let mut matched: Option<String> = None;
    for (mod_name, act_name) in pairs {
        if act_name == actor || mod_name == actor || format!("{mod_name}.{act_name}") == actor {
            if matched.is_some() {
                return None;
            }
            matched = Some(mod_name);
        }
    }
    matched
}

/// Reads the sole durable actor name (or module name fallback) from a store's recorded program.
#[must_use]
pub fn read_store_actor_name(store_path: &Path) -> Option<String> {
    let Ok(Some(prog)) = read_program_from_file(store_path) else {
        return None;
    };
    let (_, actors) = inspect_bundle_actors(&prog.bundle)?;
    if actors.len() == 1 {
        return actors.into_iter().next();
    }
    let bundle = read_bundle(&prog.bundle)?;
    let entry = bundle.files.iter().find(|f| f.path == bundle.entry)?;
    let mut sources = SourceMap::new();
    let fid = sources
        .add_bytes(entry.path.as_bytes().to_vec(), entry.content.clone())
        .ok()?;
    let mut diags = DiagBag::new();
    let p = parse_module(&sources, fid, &mut diags)?;
    let mod_name = module_name_from_syntax(&p);
    (!mod_name.is_empty()).then_some(mod_name)
}

fn reject_if_symlink(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlinked store path {}", path.display()));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("could not stat {}: {e}", path.display())),
    }
}

/// Resolves per-actor SQLite store paths for online `mo serve`.
///
/// Rule:
/// - 0 durable actors -> empty vector (no SQLite store created).
/// - 1 durable actor -> `<data>/service.sqlite` (unless `<data>/actors/<Name>.sqlite` already
///   exists without `<data>/service.sqlite`).
/// - Multiple durable actors -> `<data>/actors/<ActorName>.sqlite` (`0700` dir, `0600` file,
///   `O_NOFOLLOW`), preserving `<data>/service.sqlite` for the actor that already owns it if
///   `<data>/service.sqlite` already exists on disk.
pub fn resolve_durable_actor_stores(
    data_dir: &Path,
    durable_actors: &[(u32, String)],
) -> Result<Vec<(u32, String, PathBuf)>, String> {
    if durable_actors.is_empty() {
        return Ok(Vec::new());
    }
    for (_, name) in durable_actors {
        validate_actor_name(name)?;
    }

    let service_sqlite = data_dir.join("service.sqlite");
    let actors_dir = data_dir.join("actors");
    let has_service_sqlite = reject_if_symlink(&service_sqlite)?;

    if durable_actors.len() == 1 {
        let (svc_idx, name) = &durable_actors[0];
        if has_service_sqlite {
            return Ok(vec![(*svc_idx, name.clone(), service_sqlite)]);
        }
        let per_actor = actors_dir.join(format!("{name}.sqlite"));
        if reject_if_symlink(&per_actor)? {
            ensure_private_dir(&actors_dir)?;
            return Ok(vec![(*svc_idx, name.clone(), per_actor)]);
        }
        return Ok(vec![(*svc_idx, name.clone(), service_sqlite)]);
    }

    let owner_in_service_sqlite = if has_service_sqlite {
        read_store_actor_name(&service_sqlite)
    } else {
        None
    };
    let mut service_owner_matched = false;
    let mut resolved = Vec::with_capacity(durable_actors.len());
    let mut need_actors_dir = false;
    let mut seen_names = HashSet::new();

    for (svc_idx, name) in durable_actors {
        if !seen_names.insert(name.as_str()) {
            return Err(format!("duplicate durable actor name `{name}`"));
        }
        if !service_owner_matched && owner_in_service_sqlite.as_deref() == Some(name.as_str()) {
            service_owner_matched = true;
            resolved.push((*svc_idx, name.clone(), service_sqlite.clone()));
        } else {
            need_actors_dir = true;
            let p = actors_dir.join(format!("{name}.sqlite"));
            let _ = reject_if_symlink(&p)?;
            resolved.push((*svc_idx, name.clone(), p));
        }
    }

    if need_actors_dir {
        ensure_private_dir(&actors_dir)?;
    }
    Ok(resolved)
}

fn list_actor_store_files(data_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let actors_dir = data_dir.join("actors");
    match std::fs::symlink_metadata(&actors_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not stat {}: {e}", actors_dir.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "actor store folder {} is a symlink or not a directory",
                    actors_dir.display()
                ));
            }
        }
    }
    let entries = std::fs::read_dir(&actors_dir)
        .map_err(|e| format!("could not list {}: {e}", actors_dir.display()))?;
    let mut out = Vec::new();
    for ent in entries {
        let ent = ent.map_err(|e| format!("could not read {}: {e}", actors_dir.display()))?;
        let p = ent.path();
        let fname = ent.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        let Some(stem) = fname_str.strip_suffix(".sqlite") else {
            continue;
        };
        if reject_if_symlink(&p)? {
            out.push((stem.to_string(), p));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Discovers durable actor stores present under `data_dir` (`(actor_name_opt, store_path)`).
pub fn discover_durable_actor_stores(
    data_dir: &Path,
) -> Result<Vec<(Option<String>, PathBuf)>, String> {
    let service_sqlite = data_dir.join("service.sqlite");
    let has_service = reject_if_symlink(&service_sqlite)?;
    let actor_files = list_actor_store_files(data_dir)?;
    let mut out = Vec::with_capacity(usize::from(has_service) + actor_files.len());
    if has_service {
        out.push((read_store_actor_name(&service_sqlite), service_sqlite));
    }
    for (name, path) in actor_files {
        out.push((Some(name), path));
    }
    Ok(out)
}

/// Resolves the target SQLite store path under `data_dir` for offline CLI commands
/// (`mo history`, `mo query`, `mo replay`, `mo check --upgrade-from`, `mo serve` without entry file).
///
/// `--actor NAME` is optional when <=1 store exists and required when >1 exist.
pub fn resolve_offline_actor_store(
    data_dir: &Path,
    actor: Option<&str>,
) -> Result<PathBuf, String> {
    let service_sqlite = data_dir.join("service.sqlite");
    let has_service = match reject_if_symlink(&service_sqlite) {
        Ok(v) => v,
        Err(msg) => {
            if matches!(
                std::fs::symlink_metadata(&service_sqlite)
                    .err()
                    .map(|e| e.kind()),
                Some(std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotADirectory)
            ) {
                return Ok(service_sqlite);
            }
            return Err(msg);
        }
    };
    let actor_files = list_actor_store_files(data_dir)?;

    if let Some(name) = actor {
        validate_actor_name(name)?;
        if let Some((_, p)) = actor_files.iter().find(|(n, _)| n == name) {
            return Ok(p.clone());
        }
        if has_service {
            match read_store_actor_name(&service_sqlite) {
                Some(ref found) if found == name => return Ok(service_sqlite),
                Some(other) => {
                    let mut avail = vec![other];
                    avail.extend(actor_files.iter().map(|(n, _)| n.clone()));
                    return Err(format!(
                        "durable actor `{name}` was not found in {} (available: {})",
                        data_dir.display(),
                        avail.join(", ")
                    ));
                }
                None if actor_files.is_empty() => return Ok(service_sqlite),
                None => {}
            }
        }
        if actor_files.is_empty() && !has_service {
            return Err(format!(
                "no store found for durable actor `{name}` in {}",
                data_dir.display()
            ));
        }
        let avail: Vec<&str> = actor_files.iter().map(|(n, _)| n.as_str()).collect();
        return Err(format!(
            "durable actor `{name}` was not found in {} (available: {})",
            data_dir.display(),
            avail.join(", ")
        ));
    }

    if !has_service && actor_files.is_empty() {
        return Ok(service_sqlite);
    }
    if has_service && actor_files.is_empty() {
        return Ok(service_sqlite);
    }
    if !has_service && actor_files.len() == 1 {
        return Ok(actor_files[0].1.clone());
    }

    let mut names = Vec::new();
    if has_service {
        names.push(read_store_actor_name(&service_sqlite).unwrap_or_else(|| "service".to_string()));
    }
    for (n, _) in &actor_files {
        names.push(n.clone());
    }
    Err(format!(
        "multiple durable actors exist in {} ({}); pass `--actor NAME` to select one",
        data_dir.display(),
        names.join(", ")
    ))
}
