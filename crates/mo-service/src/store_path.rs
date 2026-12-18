use std::collections::HashSet;
use std::path::{Path, PathBuf};

use mo_base::{DiagBag, SourceMap};
use mo_check::{LoadOptions, load_bundle_with_library};
use mo_syntax::{SyntaxKind, parse_module};

use crate::binary::bundle::read_bundle;
use crate::serve::MO_EXIT_STORE_BUSY;
use crate::store::StoreStatus;
use crate::store::history::{FolderStatus, read_store_identity, read_store_identity_wait};

pub(crate) const RETIRED_STORE_MESSAGE: &str = "saved state uses the retired `service` format; keep this data folder and export its state with the previous Mo version before migrating";

pub fn validate_data_dir(data_dir: &Path) -> Result<(), String> {
    match std::fs::metadata(data_dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "mo serve can't use the data folder {}: Not a directory",
            data_dir.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "mo serve can't use the data folder {}: directory does not exist (create it first with 'mkdir -p {}'; mo serve never creates --data automatically)",
            data_dir.display(),
            data_dir.display()
        )),
        Err(e) => {
            let reason = match e.kind() {
                std::io::ErrorKind::PermissionDenied => "Permission denied",
                std::io::ErrorKind::NotADirectory => "Not a directory",
                _ => "I/O error",
            };
            Err(format!(
                "mo serve can't use the data folder {}: {reason}",
                data_dir.display()
            ))
        }
    }
}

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

#[cfg(unix)]
fn create_private_dir_all(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;

    let mut missing = Vec::new();
    let mut cur = dir;
    loop {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => break,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                let Some(parent) = cur.parent().filter(|p| !p.as_os_str().is_empty()) else {
                    break;
                };
                cur = parent;
            }
            Err(err) => return Err(format!("could not inspect {}: {err}", cur.display())),
        }
    }
    for path in missing.into_iter().rev() {
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&path) {
            Ok(()) => {
                rustix::fs::chmod(&path, rustix::fs::Mode::from_bits_truncate(0o700))
                    .map_err(|e| format!("could not chmod {} to 0700: {e}", path.display()))?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(format!("could not create {}: {err}", path.display())),
        }
    }
    Ok(())
}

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
        create_private_dir_all(dir)?;
        #[cfg(not(unix))]
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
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

pub(crate) fn inspect_bundle_actor_records(
    bundle_bytes: &[u8],
) -> Option<(bool, Vec<(String, String)>)> {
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
        let mut entry_has_main = false;
        for (i, m) in set.modules.iter().enumerate().filter(|(_, m)| !m.library) {
            let has_main = inspect_actor_syntax(&m.syntax, &m.name, &mut actors);
            entry_has_main |= i == 0 && has_main;
        }
        return Some((entry_has_main, actors));
    }
    let mut actors = Vec::new();
    let mut entry_has_main = false;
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
        let has_main = inspect_actor_syntax(&p, &module_name_from_syntax(&p), &mut actors);
        entry_has_main |= f.path == parsed.entry && has_main;
    }
    Some((entry_has_main, actors))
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
    let mut has_main = false;
    for &item in p.tree.node(items).children.iter().flatten() {
        let node = p.tree.node(item);
        if node.kind == SyntaxKind::Fn
            && let Some(name) = node.children.first().copied().flatten()
            && p.tree.node_text(name) == Some(b"main")
        {
            has_main = true;
        } else if node.kind == SyntaxKind::Actor
            && let Some(name) = node.children.first().copied().flatten()
            && let Some(bytes) = p.tree.node_text(name)
            && let Ok(name) = std::str::from_utf8(bytes)
        {
            actors.push((module.to_string(), name.to_string()));
        }
    }
    has_main
}

#[must_use]
pub fn inspect_bundle_actors(bundle_bytes: &[u8]) -> Option<(bool, Vec<String>)> {
    let (entry_has_main, pairs) = inspect_bundle_actor_records(bundle_bytes)?;
    Some((
        entry_has_main,
        pairs.into_iter().map(|(_, name)| name).collect(),
    ))
}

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
            let has_top_level_service = std::str::from_utf8(&f.content).is_ok_and(|text| {
                text.lines().any(|line| {
                    let trimmed = line.trim_end();
                    trimmed == "service"
                        || trimmed
                            .strip_prefix("service")
                            .is_some_and(|rest| rest.starts_with([' ', '\t']))
                })
            });
            if !has_top_level_service {
                return false;
            }
            let mut sources = SourceMap::new();
            let Ok(id) = sources.add_bytes(f.path.into_bytes(), f.content) else {
                return false;
            };
            let mut diags = DiagBag::new();
            let parsed = parse_module(&sources, id, &mut diags);
            parsed.is_none() || !diags.is_empty()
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

fn parse_store_identity_actor_name(
    store_path: &Path,
    owner: Option<String>,
    program: Option<crate::store::programs::StoredProgram>,
) -> Result<Option<String>, String> {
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

fn read_store_actor_name(store_path: &Path, recover: bool) -> Result<Option<String>, String> {
    let (owner, program) = read_store_identity(store_path, recover).map_err(|e| {
        format!(
            "could not determine the owner of {}: {e:?}",
            store_path.display()
        )
    })?;
    parse_store_identity_actor_name(store_path, owner, program)
}

fn store_busy_error(path: &Path) -> (i32, String) {
    (
        MO_EXIT_STORE_BUSY,
        format!(
            "mo serve: could not open saved state at {}: {}; stopped waiting",
            path.display(),
            StoreStatus::Busy.text().unwrap_or("store busy")
        ),
    )
}

fn read_store_actor_name_wait(
    store_path: &Path,
    recover: bool,
) -> Result<Option<String>, (i32, String)> {
    let (owner, program) = match read_store_identity_wait(store_path, recover) {
        Ok(v) => v,
        Err(FolderStatus::Owned) => return Err(store_busy_error(store_path)),
        Err(e) => {
            return Err((
                1,
                format!(
                    "error E1409: could not determine the owner of {}: {e:?}",
                    store_path.display()
                ),
            ));
        }
    };
    parse_store_identity_actor_name(store_path, owner, program)
        .map_err(|msg| (1, format!("error E1409: {msg}")))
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

pub fn discover_durable_actor_stores(
    data_dir: &Path,
) -> Result<Vec<(Option<String>, PathBuf)>, String> {
    let service_sqlite = data_dir.join("service.sqlite");
    let has_service = reject_if_symlink(&service_sqlite)?;
    let actor_files = list_actor_store_files(data_dir)?;
    let mut out = Vec::with_capacity(usize::from(has_service) + actor_files.len());
    if has_service {
        out.push((
            read_store_actor_name(&service_sqlite, true)?,
            service_sqlite,
        ));
    }
    for (name, path) in actor_files {
        out.push((Some(name), path));
    }
    Ok(out)
}

pub type StoreResolveErr = (i32, String);
pub type DiscoveredActorStores = Vec<(Option<String>, PathBuf)>;
pub type ResolvedActorStores = Vec<(u32, String, PathBuf)>;

pub fn list_probe_store_paths(data_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let service_sqlite = data_dir.join("service.sqlite");
    let has_service = reject_if_symlink(&service_sqlite)?;
    let actor_files = list_actor_store_files(data_dir)?;
    let mut out = Vec::with_capacity(usize::from(has_service) + actor_files.len());
    if has_service {
        out.push(service_sqlite);
    }
    for (_, path) in actor_files {
        out.push(path);
    }
    Ok(out)
}

pub fn discover_durable_actor_stores_wait(
    data_dir: &Path,
) -> Result<DiscoveredActorStores, StoreResolveErr> {
    let service_sqlite = data_dir.join("service.sqlite");
    let has_service =
        reject_if_symlink(&service_sqlite).map_err(|m| (1, format!("error E1409: {m}")))?;
    let actor_files =
        list_actor_store_files(data_dir).map_err(|m| (1, format!("error E1409: {m}")))?;
    let mut out = Vec::with_capacity(usize::from(has_service) + actor_files.len());
    if has_service {
        out.push((
            read_store_actor_name_wait(&service_sqlite, true)?,
            service_sqlite,
        ));
    }
    for (name, path) in actor_files {
        out.push((Some(name), path));
    }
    Ok(out)
}

pub fn resolve_durable_actor_stores_wait(
    data_dir: &Path,
    durable_actors: &[(u32, String)],
) -> Result<ResolvedActorStores, StoreResolveErr> {
    if durable_actors.is_empty() {
        return Ok(Vec::new());
    }
    for (_, name) in durable_actors {
        validate_actor_name(name).map_err(|m| (1, format!("error E1409: {m}")))?;
    }

    let service_sqlite = data_dir.join("service.sqlite");
    let actors_dir = data_dir.join("actors");
    let has_service_sqlite =
        reject_if_symlink(&service_sqlite).map_err(|m| (1, format!("error E1409: {m}")))?;

    if durable_actors.len() == 1 {
        let (svc_idx, name) = &durable_actors[0];
        let per_actor = actors_dir.join(format!("{name}.sqlite"));
        if reject_if_symlink(&per_actor).map_err(|m| (1, format!("error E1409: {m}")))? {
            ensure_private_dir(&actors_dir).map_err(|m| (1, format!("error E1409: {m}")))?;
            if has_service_sqlite {
                match read_store_actor_name_wait(&service_sqlite, true)? {
                    Some(owner) if owner != *name => {}
                    _ => {
                        return Err((
                            1,
                            format!(
                                "error E1409: cannot choose between two stores for actor `{name}`"
                            ),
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
            read_store_actor_name_wait(&service_sqlite, true)?.ok_or_else(|| {
                (
                    1,
                    format!(
                        "error E1409: {} has no recorded actor owner",
                        service_sqlite.display()
                    ),
                )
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
            return Err((
                1,
                format!("error E1409: duplicate durable actor name `{name}`"),
            ));
        }
        if !service_owner_matched && owner_in_service_sqlite.as_deref() == Some(name.as_str()) {
            service_owner_matched = true;
            resolved.push((*svc_idx, name.clone(), service_sqlite.clone()));
        } else {
            need_actors_dir = true;
            let p = actors_dir.join(format!("{name}.sqlite"));
            let _ = reject_if_symlink(&p).map_err(|m| (1, format!("error E1409: {m}")))?;
            resolved.push((*svc_idx, name.clone(), p));
        }
    }

    if need_actors_dir {
        ensure_private_dir(&actors_dir).map_err(|m| (1, format!("error E1409: {m}")))?;
    }
    Ok(resolved)
}

pub fn resolve_single_serve_store_wait(
    data_dir: &Path,
    actor: Option<&str>,
    candidate_bundle: Option<&[u8]>,
) -> Result<PathBuf, (i32, String)> {
    refuse_legacy_actor_store(data_dir).map_err(|m| (1, format!("error E1409: {m}")))?;
    let service_sqlite = data_dir.join("service.sqlite");
    let actors_dir = data_dir.join("actors");
    let has_service =
        reject_if_symlink(&service_sqlite).map_err(|m| (1, format!("error E1409: {m}")))?;
    let actor_files =
        list_actor_store_files(data_dir).map_err(|m| (1, format!("error E1409: {m}")))?;

    if let Some(name) = actor {
        validate_actor_name(name).map_err(|m| (1, format!("error E1409: {m}")))?;
        if let Some((_, p)) = actor_files.iter().find(|(n, _)| n == name) {
            return Ok(p.clone());
        }
        if has_service {
            match read_store_actor_name_wait(&service_sqlite, true)? {
                Some(ref found) if found == name => return Ok(service_sqlite),
                Some(other) => {
                    if candidate_bundle.is_some_and(|b| {
                        inspect_bundle_actors(b).is_some_and(|(_, names)| {
                            names.len() > 1 && names.iter().any(|n| n == name)
                        })
                    }) {
                        ensure_private_dir(&actors_dir)
                            .map_err(|m| (1, format!("error E1409: {m}")))?;
                        return Ok(actors_dir.join(format!("{name}.sqlite")));
                    }
                    let mut avail = vec![other];
                    avail.extend(actor_files.iter().map(|(n, _)| n.clone()));
                    return Err((
                        1,
                        format!(
                            "error E1409: durable actor `{name}` was not found in {} (available: {})",
                            data_dir.display(),
                            avail.join(", ")
                        ),
                    ));
                }
                None if actor_files.is_empty() => return Ok(service_sqlite),
                None => {}
            }
        }
        if candidate_bundle.is_some_and(|b| {
            inspect_bundle_actors(b)
                .is_some_and(|(_, names)| names.len() > 1 && names.iter().any(|n| n == name))
        }) {
            ensure_private_dir(&actors_dir).map_err(|m| (1, format!("error E1409: {m}")))?;
            return Ok(actors_dir.join(format!("{name}.sqlite")));
        }
        if actor_files.is_empty() && !has_service {
            return Ok(service_sqlite);
        }
        let avail: Vec<&str> = actor_files.iter().map(|(n, _)| n.as_str()).collect();
        return Err((
            1,
            format!(
                "error E1409: durable actor `{name}` was not found in {} (available: {})",
                data_dir.display(),
                avail.join(", ")
            ),
        ));
    }

    if actor_files.is_empty() {
        return Ok(service_sqlite);
    }
    if !has_service && actor_files.len() == 1 {
        return Ok(actor_files[0].1.clone());
    }
    let mut names = Vec::new();
    if has_service {
        names.push(
            read_store_actor_name_wait(&service_sqlite, true)?
                .unwrap_or_else(|| "service".to_string()),
        );
    }
    for (n, _) in &actor_files {
        names.push(n.clone());
    }
    Err((
        1,
        format!(
            "error E1409: multiple durable actors exist in {} ({}); pass `--actor NAME` to select one",
            data_dir.display(),
            names.join(", ")
        ),
    ))
}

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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::binary::bundle::{BundleFile, write_bundle};
    use crate::binary::compile_context::write_compile_context;
    use crate::store::programs::StoredProgram;
    use crate::store::{ServiceStore, StoreRecord, StoreRecordKind};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("mo-store-path-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("mkdir");
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SINGLE_ACTOR_SRC: &str = "module Alpha\nstruct S\n  x: Int\nend\ndurable actor Worker\n  state S = S(x: 0)\n  calls get\nend\nfn get(s: S, _now: Time) : Int\n  s.x\nend\nfn main(console: Console) : Unit\n  console.print(\"ok\")\nend\n";
    const DUAL_ACTOR_SRC: &str = "module Dual\nstruct S\n  x: Int\nend\ndurable actor One\n  state S = S(x: 0)\n  calls get1\nend\ndurable actor Two\n  state S = S(x: 0)\n  calls get2\nend\nfn get1(s: S, _now: Time) : Int\n  s.x\nend\nfn get2(s: S, _now: Time) : Int\n  s.x\nend\n";
    const RETIRED_SERVICE_SRC: &str = "module Legacy\nservice Old\n  state Int = 0\nend\n";

    fn make_bundle(entry: &str, files: &[(&str, &str)]) -> (Vec<u8>, [u8; 32]) {
        let bf: Vec<BundleFile> = files
            .iter()
            .map(|(p, c)| BundleFile {
                path: (*p).to_string(),
                content: c.as_bytes().to_vec(),
            })
            .collect();
        write_bundle(entry, &bf).expect("valid bundle")
    }

    fn init_store(path: &Path, owner: Option<&str>, bundle: Vec<u8>, digest: [u8; 32]) {
        let mut store = ServiceStore::open(Some(path)).expect("open store");
        store.pending_owner = owner.map(ToString::to_string);
        let (context, context_digest) =
            write_compile_context("", &[], None).expect("empty compile context");
        let prog = StoredProgram {
            source: digest,
            build: [2; 32],
            schema: [3; 32],
            context_digest,
            image: 7,
            ordinal: 0,
            bundle,
            context,
        };
        let snap = StoreRecord {
            kind: StoreRecordKind::State,
            sequence: 0,
            image: 7,
            bytes: vec![1, 2, 3],
        };
        store.record_program(&prog, &snap).expect("record_program");
    }

    #[test]
    fn validate_actor_name_and_ensure_private_dir_enforce_boundaries() {
        assert!(validate_actor_name("Worker_1-a").is_ok());
        for bad in ["", ".", "..", "a/b", "a b", "a.b", "../escape"] {
            assert!(validate_actor_name(bad).is_err(), "expected invalid: {bad}");
        }

        let tmp = TempDir::new("dir");
        let sub = tmp.0.join("actors");
        ensure_private_dir(&sub).expect("create private dir");
        assert!(sub.is_dir());

        let file = tmp.0.join("not-a-dir");
        fs::write(&file, b"x").expect("write file");
        assert!(ensure_private_dir(&file).is_err());

        #[cfg(unix)]
        {
            let link = tmp.0.join("link-dir");
            std::os::unix::fs::symlink(&sub, &link).expect("symlink");
            assert!(ensure_private_dir(&link).is_err());
        }
    }

    #[test]
    fn bundle_actor_inspection_and_identity_resolution() {
        let (single, _) = make_bundle("alpha.mo", &[("alpha.mo", SINGLE_ACTOR_SRC)]);
        let (has_main, actors) = inspect_bundle_actors(&single).expect("inspect single");
        assert!(has_main);
        assert_eq!(actors, vec!["Worker"]);
        assert_eq!(
            resolve_durable_actor_module(&single, "Worker").as_deref(),
            Some("Alpha")
        );
        assert_eq!(
            resolve_durable_actor_module(&single, "Alpha.Worker").as_deref(),
            Some("Alpha")
        );
        assert_eq!(
            resolve_durable_actor_module(&single, "Alpha").as_deref(),
            Some("Alpha")
        );
        assert_eq!(resolve_durable_actor_module(&single, "Missing"), None);
        assert!(!uses_retired_service(&single));

        let (with_manifest, _) = make_bundle(
            "alpha.mo",
            &[
                ("mo.toml", "[package]\nname = \"alpha\"\n"),
                ("alpha.mo", SINGLE_ACTOR_SRC),
            ],
        );
        let (manifest_main, manifest_actors) =
            inspect_bundle_actors(&with_manifest).expect("inspect manifest bundle");
        assert!(manifest_main);
        assert_eq!(manifest_actors, vec!["Worker"]);

        let (dual, _) = make_bundle("dual.mo", &[("dual.mo", DUAL_ACTOR_SRC)]);
        assert_eq!(resolve_actor_identity(&dual, None), None);
        assert_eq!(
            resolve_actor_identity(&dual, Some("Two")),
            Some(("Dual".to_string(), "Two".to_string()))
        );

        let (retired, _) = make_bundle("legacy.mo", &[("legacy.mo", RETIRED_SERVICE_SRC)]);
        assert!(uses_retired_service(&retired));
    }

    #[test]
    fn legacy_and_symlinked_stores_are_refused() {
        let tmp = TempDir::new("legacy");
        assert!(refuse_legacy_actor_store(&tmp.0).is_ok());

        let legacy_file = tmp.0.join("actors.sqlite");
        fs::write(&legacy_file, b"old").expect("write legacy");
        let err = refuse_legacy_actor_store(&tmp.0).expect_err("legacy refused");
        assert!(err.contains("legacy durable actor snapshots"), "{err}");

        #[cfg(unix)]
        {
            let tmp2 = TempDir::new("symlink");
            let real = tmp2.0.join("real.sqlite");
            fs::write(&real, b"x").expect("write real");
            let sym = tmp2.0.join("service.sqlite");
            std::os::unix::fs::symlink(&real, &sym).expect("symlink");
            assert!(resolve_durable_actor_stores(&tmp2.0, &[(0, "Worker".to_string())]).is_err());
            assert!(discover_durable_actor_stores(&tmp2.0).is_err());
            assert!(discover_durable_actor_stores_wait(&tmp2.0).is_err());
            assert!(list_probe_store_paths(&tmp2.0).is_err());
            assert!(resolve_offline_actor_store(&tmp2.0, None).is_err());
        }
    }

    #[test]
    fn resolve_discover_and_offline_paths_across_single_and_multi_actor_layouts() {
        let tmp = TempDir::new("multi");
        let (single_b, single_d) = make_bundle("alpha.mo", &[("alpha.mo", SINGLE_ACTOR_SRC)]);
        let (dual_b, dual_d) = make_bundle("dual.mo", &[("dual.mo", DUAL_ACTOR_SRC)]);
        let (retired_b, retired_d) =
            make_bundle("legacy.mo", &[("legacy.mo", RETIRED_SERVICE_SRC)]);

        assert!(
            resolve_durable_actor_stores(&tmp.0, &[])
                .expect("empty")
                .is_empty()
        );
        assert!(
            resolve_durable_actor_stores_wait(&tmp.0, &[])
                .expect("empty wait")
                .is_empty()
        );

        let svc_path = tmp.0.join("service.sqlite");
        init_store(&svc_path, Some("Alpha.Worker"), single_b.clone(), single_d);

        let actors_dir = tmp.0.join("actors");
        ensure_private_dir(&actors_dir).expect("actors dir");
        let two_path = actors_dir.join("Two.sqlite");
        init_store(&two_path, Some("Dual.Two"), dual_b.clone(), dual_d);

        let probes = list_probe_store_paths(&tmp.0).expect("probe paths");
        assert_eq!(probes, vec![svc_path.clone(), two_path.clone()]);

        let disc = discover_durable_actor_stores(&tmp.0).expect("discover");
        assert_eq!(
            disc,
            vec![
                (Some("Worker".to_string()), svc_path.clone()),
                (Some("Two".to_string()), two_path.clone()),
            ]
        );
        let disc_wait = discover_durable_actor_stores_wait(&tmp.0).expect("discover wait");
        assert_eq!(disc_wait, disc);

        let multi = resolve_durable_actor_stores(
            &tmp.0,
            &[(0, "Worker".to_string()), (1, "Two".to_string())],
        )
        .expect("resolve multi");
        assert_eq!(multi[0].2, svc_path);
        assert_eq!(multi[1].2, two_path);

        let multi_wait = resolve_durable_actor_stores_wait(
            &tmp.0,
            &[(0, "Worker".to_string()), (1, "Two".to_string())],
        )
        .expect("resolve multi wait");
        assert_eq!(multi_wait, multi);

        assert!(
            resolve_durable_actor_stores(
                &tmp.0,
                &[(0, "Worker".to_string()), (1, "Worker".to_string())],
            )
            .is_err()
        );
        assert!(
            resolve_durable_actor_stores_wait(
                &tmp.0,
                &[(0, "Worker".to_string()), (1, "Worker".to_string())],
            )
            .is_err()
        );

        let dup_worker = actors_dir.join("Worker.sqlite");
        init_store(
            &dup_worker,
            Some("Alpha.Worker"),
            single_b.clone(),
            single_d,
        );
        let conflict = resolve_durable_actor_stores(&tmp.0, &[(0, "Worker".to_string())])
            .expect_err("ambiguous dual store");
        assert!(
            conflict.contains("cannot choose between two stores"),
            "{conflict}"
        );
        let (_, conflict_wait) =
            resolve_durable_actor_stores_wait(&tmp.0, &[(0, "Worker".to_string())])
                .expect_err("ambiguous dual store wait");
        assert!(
            conflict_wait.contains("cannot choose between two stores"),
            "{conflict_wait}"
        );
        fs::remove_file(&dup_worker).expect("remove dup");

        let single_two = resolve_durable_actor_stores(&tmp.0, &[(1, "Two".to_string())])
            .expect("single actor in actors/ with different owner in service.sqlite");
        assert_eq!(single_two[0].2, two_path);
        let single_two_wait = resolve_durable_actor_stores_wait(&tmp.0, &[(1, "Two".to_string())])
            .expect("single actor wait");
        assert_eq!(single_two_wait, single_two);

        assert_eq!(
            resolve_single_serve_store_wait(&tmp.0, Some("Two"), None).expect("serve Two"),
            two_path
        );
        assert_eq!(
            resolve_single_serve_store_wait(&tmp.0, Some("Worker"), None).expect("serve Worker"),
            svc_path
        );
        assert_eq!(
            resolve_single_serve_store_wait(&tmp.0, Some("One"), Some(&dual_b))
                .expect("serve new actor in multi bundle"),
            actors_dir.join("One.sqlite")
        );
        let (_, missing_err) =
            resolve_single_serve_store_wait(&tmp.0, Some("Ghost"), None).expect_err("missing");
        assert!(
            missing_err.contains("available: Worker, Two"),
            "{missing_err}"
        );
        let (_, ambig_err) =
            resolve_single_serve_store_wait(&tmp.0, None, None).expect_err("ambiguous");
        assert!(ambig_err.contains("pass `--actor NAME`"), "{ambig_err}");

        assert_eq!(
            resolve_offline_actor_store(&tmp.0, Some("Two")).expect("offline Two"),
            two_path
        );
        assert_eq!(
            resolve_offline_actor_store(&tmp.0, Some("Worker")).expect("offline Worker"),
            svc_path
        );
        let offline_miss =
            resolve_offline_actor_store(&tmp.0, Some("Ghost")).expect_err("offline missing");
        assert!(
            offline_miss.contains("available: Worker, Two"),
            "{offline_miss}"
        );
        let offline_ambig =
            resolve_offline_actor_store(&tmp.0, None).expect_err("offline ambiguous");
        assert!(
            offline_ambig.contains("pass `--actor NAME`"),
            "{offline_ambig}"
        );

        let tmp_only_actor = TempDir::new("only-actor");
        let solo_dir = tmp_only_actor.0.join("actors");
        ensure_private_dir(&solo_dir).expect("solo actors");
        let solo = solo_dir.join("Solo.sqlite");
        init_store(&solo, Some("Alpha.Solo"), single_b.clone(), single_d);
        assert_eq!(
            resolve_single_serve_store_wait(&tmp_only_actor.0, None, None).expect("serve solo"),
            solo
        );
        assert_eq!(
            resolve_offline_actor_store(&tmp_only_actor.0, None).expect("offline solo"),
            solo
        );
        assert!(resolve_offline_actor_store(&tmp_only_actor.0, Some("Other")).is_err());

        let tmp_empty = TempDir::new("empty");
        assert_eq!(
            resolve_single_serve_store_wait(&tmp_empty.0, None, None).expect("serve empty"),
            tmp_empty.0.join("service.sqlite")
        );
        assert_eq!(
            resolve_single_serve_store_wait(&tmp_empty.0, Some("One"), Some(&dual_b))
                .expect("serve empty multi"),
            tmp_empty.0.join("actors/One.sqlite")
        );
        assert!(resolve_offline_actor_store(&tmp_empty.0, Some("Missing")).is_err());

        let tmp_fallback = TempDir::new("fallback");
        let fb_svc = tmp_fallback.0.join("service.sqlite");
        init_store(&fb_svc, None, single_b, single_d);
        let disc_fb = discover_durable_actor_stores(&tmp_fallback.0).expect("discover fallback");
        assert_eq!(disc_fb, vec![(Some("Worker".to_string()), fb_svc)]);

        let tmp_retired = TempDir::new("retired");
        init_store(
            &tmp_retired.0.join("service.sqlite"),
            None,
            retired_b,
            retired_d,
        );
        let ret_err = discover_durable_actor_stores(&tmp_retired.0).expect_err("retired refused");
        assert!(ret_err.contains("retired `service` format"), "{ret_err}");
    }
}
