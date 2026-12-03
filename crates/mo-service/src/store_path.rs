//! Durable actor SQLite store layout resolution (`<data>/service.sqlite` vs
//! `<data>/actors/<ActorName>.sqlite`), directory hardening (`0700` dir, `0600` file,
//! symlink rejection), and offline `--actor NAME` discovery.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use mo_base::{DiagBag, SourceMap};
use mo_check::{LoadOptions, load_bundle_with_library};
use mo_def::ErrorCode;
use mo_syntax::{SyntaxKind, parse_module};

use crate::binary::bundle::read_bundle;
use crate::store::history::read_store_identity;

pub(crate) const RETIRED_STORE_MESSAGE: &str = "saved state uses the retired `service` format; keep this data folder and export its state with the previous Mo version before migrating";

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
    if parsed
        .files
        .iter()
        .any(|f| f.path == "mo.toml" || f.path.ends_with("/mo.toml"))
    {
        let mut sources = SourceMap::new();
        for f in parsed
            .files
            .iter()
            .filter(|f| f.path == parsed.entry)
            .chain(parsed.files.iter().filter(|f| f.path != parsed.entry))
        {
            sources
                .add_bytes(f.path.as_bytes().to_vec(), f.content.clone())
                .ok()?;
        }
        let opts = LoadOptions {
            upgrade: true,
            ..LoadOptions::default()
        };
        let set = load_bundle_with_library(&mut sources, &opts, &mut DiagBag::new())?;
        let mut actors = Vec::new();
        let mut entry_has_api = false;
        for (i, m) in set.modules.iter().enumerate().filter(|(_, m)| !m.library) {
            let api = inspect_actor_syntax(&m.syntax, &m.name, &mut actors);
            entry_has_api |= i == 0 && api;
        }
        return Some((entry_has_api, actors));
    }
    let mut actors = Vec::new();
    let mut entry_has_api = false;
    for f in &parsed.files {
        if f.path == "mo.lock" || f.path.ends_with("/mo.lock") {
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
        let api = inspect_actor_syntax(&p, &module_name_from_syntax(&p), &mut actors);
        entry_has_api |= f.path == parsed.entry && api;
    }
    Some((entry_has_api, actors))
}

fn inspect_actor_syntax(
    p: &mo_syntax::ModuleSyntax,
    module: &str,
    actors: &mut Vec<(String, String)>,
) -> bool {
    let root = p.tree.node(p.root);
    let Some(items) = root.children.get(1).copied().flatten() else {
        return false;
    };
    let mut api = false;
    for &item in p.tree.node(items).children.iter().flatten() {
        let node = p.tree.node(item);
        if node.kind == SyntaxKind::Api {
            api = true;
        } else if node.kind == SyntaxKind::Actor
            && node.children.get(2).copied().flatten().is_some()
            && let Some(name) = node.children.first().copied().flatten()
            && let Some(bytes) = p.tree.node_text(name)
            && let Ok(name) = std::str::from_utf8(bytes)
        {
            actors.push((module.to_string(), name.to_string()));
        }
    }
    api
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
    resolve_actor_identity(bundle_bytes, Some(actor)).map(|(module, _)| module)
}

pub(crate) fn resolve_actor_identity(
    bundle: &[u8],
    actor: Option<&str>,
) -> Option<(String, String)> {
    let (_, pairs) = inspect_bundle_actor_records(bundle)?;
    let mut matches: Vec<_> = pairs
        .iter()
        .filter(|(module, name)| actor.is_none_or(|a| a == name || a == format!("{module}.{name}")))
        .collect();
    if matches.is_empty()
        && let Some(actor) = actor
    {
        matches.extend(pairs.iter().filter(|(module, _)| actor == module));
    }
    match matches.as_slice() {
        [one] => Some((*one).clone()),
        _ => None,
    }
}

pub(crate) fn uses_retired_service(bundle: &[u8]) -> bool {
    read_bundle(bundle).is_some_and(|bundle| {
        bundle.files.into_iter().any(|f| {
            let mut sources = SourceMap::new();
            let Ok(id) = sources.add_bytes(f.path.into_bytes(), f.content) else {
                return false;
            };
            let mut diags = DiagBag::new();
            let _ = parse_module(&sources, id, &mut diags);
            diags
                .items()
                .iter()
                .any(|d| d.code == ErrorCode::ServiceBlock)
        })
    })
}

pub(crate) fn refuse_legacy_actor_store(data_dir: &Path) -> Result<(), String> {
    let path = data_dir.join("actors.sqlite");
    if reject_if_symlink(&path)? {
        return Err(format!(
            "{} contains legacy durable actor snapshots; keep this data folder and export them with the previous Mo version before migrating",
            path.display()
        ));
    }
    Ok(())
}

fn read_store_actor_name(store_path: &Path, recover: bool) -> Result<Option<String>, String> {
    let (owner, program) = read_store_identity(store_path, recover).map_err(|e| {
        format!(
            "could not determine the owner of {}: {e:?}",
            store_path.display()
        )
    })?;
    if let Some(owner) = owner {
        let Some((module, name)) = owner.rsplit_once('.') else {
            return Err(format!(
                "invalid recorded actor owner in {}",
                store_path.display()
            ));
        };
        for segment in module.split('.').chain(std::iter::once(name)) {
            validate_actor_name(segment)?;
        }
        return Ok(Some(name.to_string()));
    }
    let Some(prog) = program else {
        return Ok(None);
    };
    if uses_retired_service(&prog.bundle) {
        return Err(RETIRED_STORE_MESSAGE.to_string());
    }
    let (_, actors) = inspect_bundle_actors(&prog.bundle)
        .ok_or_else(|| format!("invalid recorded bundle in {}", store_path.display()))?;
    if actors.len() == 1 {
        return Ok(actors.into_iter().next());
    }
    Err(format!(
        "{} has no unambiguous recorded actor owner",
        store_path.display()
    ))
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
        let per_actor = actors_dir.join(format!("{name}.sqlite"));
        if reject_if_symlink(&per_actor)? {
            ensure_private_dir(&actors_dir)?;
            if has_service_sqlite {
                match read_store_actor_name(&service_sqlite, true)? {
                    Some(owner) if owner != *name => {}
                    _ => {
                        return Err(format!(
                            "cannot choose between two stores for actor `{name}`"
                        ));
                    }
                }
            }
            return Ok(vec![(*svc_idx, name.clone(), per_actor)]);
        }
        return Ok(vec![(*svc_idx, name.clone(), service_sqlite)]);
    }

    let owner_in_service_sqlite = if has_service_sqlite {
        Some(
            read_store_actor_name(&service_sqlite, true)?.ok_or_else(|| {
                format!("{} has no recorded actor owner", service_sqlite.display())
            })?,
        )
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
        out.push((
            read_store_actor_name(&service_sqlite, false)?,
            service_sqlite,
        ));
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
            match read_store_actor_name(&service_sqlite, false)? {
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
        names.push(
            read_store_actor_name(&service_sqlite, false)?.unwrap_or_else(|| "service".to_string()),
        );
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
