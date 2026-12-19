use std::cell::RefCell;
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_FILE_IO_BYTES, MO_LIMIT_HOST_PATH_SIZE, MO_LIMIT_OPEN_FILES, MO_LIMIT_OPEN_FOLDERS,
    MO_LIMIT_PATH_LINKS, MO_LIMIT_PATH_STEPS, MO_LIMIT_VALUE_BYTES,
};
use mo_heap::{Heap, ScratchGuard, Value};
#[cfg(target_os = "linux")]
use rustix::fs::RawDir;
use rustix::fs::{
    AtFlags, CWD, FileType, FlockOperation, Mode, OFlags, Stat, flock, fstat, ftruncate, mkdirat,
    openat, readlinkat, renameat, statat, unlinkat,
};
use rustix::io::{Errno, fcntl_dupfd_cloexec, pread, pwrite, read, write};

use crate::HostError;
use crate::files_common::make_stat;
use crate::files_common::{
    EntryKind, FileProblem, RESERVED_SERVICE_STORE_NAMES, errno_to_problem, find_case_tag,
    is_reserved_service_store_path, make_file_error, make_file_ok, make_names_or_entries,
    normalize_path,
};

pub(crate) struct ProtectedStoreIds {
    root_id: Option<(i128, i128)>,
    actors_dir_id: Option<(i128, i128)>,
    store_ids: Vec<(i128, i128)>,
    root_path: Option<String>,
}

pub(crate) fn stat_identity(st: &Stat) -> (i128, i128) {
    (i128::from(st.st_dev), i128::from(st.st_ino))
}

fn path_matches_protected_prefix(root_path: &str, candidate: &str) -> bool {
    let rel = if root_path == "/" {
        candidate.strip_prefix('/')
    } else {
        candidate
            .strip_prefix(root_path)
            .and_then(|rest| rest.strip_prefix('/'))
    };
    rel.is_some_and(is_reserved_service_store_path)
}

impl ProtectedStoreIds {
    pub(crate) fn collect(root_fd: BorrowedFd<'_>) -> Self {
        let root_id = fstat(root_fd).ok().map(|st| stat_identity(&st));
        let mut actors_dir_id = None;
        let mut store_ids = Vec::new();
        for name in RESERVED_SERVICE_STORE_NAMES {
            if let Ok(st) = statat(root_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                let id = stat_identity(&st);
                if name == "actors" {
                    actors_dir_id = Some(id);
                }
                if !store_ids.contains(&id) {
                    store_ids.push(id);
                }
            }
        }
        if let Ok(actors_fd) = openat(
            root_fd,
            "actors",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            if let Ok(st) = fstat(&actors_fd) {
                let id = stat_identity(&st);
                actors_dir_id = Some(id);
                if !store_ids.contains(&id) {
                    store_ids.push(id);
                }
            }
            if let Ok(mut entries) = rustix::fs::Dir::read_from(&actors_fd) {
                let mut count = 0u64;
                while let Some(Ok(entry)) = entries.read() {
                    let raw = entry.file_name();
                    if matches!(raw.to_bytes(), b"." | b"..") {
                        continue;
                    }
                    count += 1;
                    if count > MO_LIMIT_OPEN_FOLDERS {
                        break;
                    }
                    if let Ok(st) = statat(&actors_fd, raw, AtFlags::SYMLINK_NOFOLLOW) {
                        let id = stat_identity(&st);
                        if !store_ids.contains(&id) {
                            store_ids.push(id);
                        }
                    }
                }
            }
        }
        let root_path = dir_fd_path(root_fd, false);
        Self {
            root_id,
            actors_dir_id,
            store_ids,
            root_path,
        }
    }

    pub(crate) fn is_root_stat(&self, st: &Stat) -> bool {
        self.root_id == Some(stat_identity(st))
    }

    pub(crate) fn matches_stat(&self, st: &Stat) -> bool {
        self.store_ids.contains(&stat_identity(st))
    }

    pub(crate) fn fd_is_protected(&self, fd: BorrowedFd<'_>) -> bool {
        if let Ok(st) = fstat(fd) {
            let id = stat_identity(&st);
            if self.actors_dir_id == Some(id) || self.store_ids.contains(&id) {
                return true;
            }
        }
        if let (Some(root_path), Some(fd_path)) = (&self.root_path, dir_fd_path(fd, false))
            && path_matches_protected_prefix(root_path, &fd_path)
        {
            return true;
        }
        false
    }

    pub(crate) fn target_is_protected(
        &self,
        parent_fd: BorrowedFd<'_>,
        leaf: &str,
        leaf_stat: Option<&Stat>,
    ) -> bool {
        if leaf_stat.is_some_and(|st| self.matches_stat(st)) {
            return true;
        }
        if self.fd_is_protected(parent_fd) {
            return true;
        }
        if let Ok(parent_st) = fstat(parent_fd)
            && self.is_root_stat(&parent_st)
            && is_reserved_service_store_path(leaf)
        {
            return true;
        }
        if leaf_stat.is_none()
            && !leaf.is_empty()
            && leaf != "."
            && let Ok(st) = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW)
            && self.matches_stat(&st)
        {
            return true;
        }
        false
    }

    fn step_is_protected(
        &self,
        cur_fd: BorrowedFd<'_>,
        component_bytes: &[u8],
        st_opt: Option<&Stat>,
    ) -> bool {
        if let Ok(leaf) = std::str::from_utf8(component_bytes) {
            self.target_is_protected(cur_fd, leaf, st_opt)
        } else {
            self.fd_is_protected(cur_fd) || st_opt.is_some_and(|st| self.matches_stat(st))
        }
    }

    pub(crate) fn result_is_protected(&self, mode: PathMode, res: &PathResult) -> bool {
        match mode {
            PathMode::Remove => {
                self.target_is_protected(res.fd.as_fd(), &res.name, Some(&res.stat))
            }
            PathMode::StrictParent => self.target_is_protected(res.fd.as_fd(), &res.name, None),
            PathMode::Exists => {
                self.matches_stat(&res.stat)
                    || self.target_is_protected(res.fd.as_fd(), &res.name, Some(&res.stat))
            }
            PathMode::Read
            | PathMode::Write
            | PathMode::Append
            | PathMode::Folder
            | PathMode::MakeFolder => {
                self.matches_stat(&res.stat) || self.fd_is_protected(res.fd.as_fd())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathMode {
    Read,
    Write,
    Append,
    Folder,
    MakeFolder,
    Remove,
    Exists,
    StrictParent,
}

pub(crate) struct PathResult {
    pub(crate) fd: OwnedFd,
    pub(crate) name: String,
    pub(crate) stat: Stat,
}

struct RealFolderInner {
    fd: OwnedFd,
    pending: bool,
    forbidden: bool,
    protect_service_stores: bool,
    parent: Option<Rc<RealFolder>>,
    prefix: String,
}

pub(crate) struct RealFolder {
    inner: RefCell<RealFolderInner>,
    open_folders: std::sync::Arc<crate::HandleCounter>,
}

impl Drop for RealFolder {
    fn drop(&mut self) {
        self.open_folders.release();
    }
}

pub(crate) struct RealOpenFile {
    fd: OwnedFd,
    path: Value,
    read_only: bool,
    open_files: std::sync::Arc<crate::HandleCounter>,
}

impl Drop for RealOpenFile {
    fn drop(&mut self) {
        self.open_files.release();
    }
}

pub(crate) struct ResolverState {
    #[cfg(target_os = "linux")]
    pub(crate) kernel_probed: bool,
    #[cfg(target_os = "linux")]
    pub(crate) kernel_available: bool,
    pub(crate) force_fallback: bool,
}

impl ResolverState {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            kernel_probed: false,
            #[cfg(target_os = "linux")]
            kernel_available: false,
            force_fallback: false,
        }
    }
}

pub(crate) fn raise_nofile_limit_best_effort() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let mut budget = getrlimit(Resource::Nofile);
    let wanted = MO_LIMIT_OPEN_FOLDERS + MO_LIMIT_OPEN_FILES + 64 + 16 + 32 + 32;
    let target = match budget.maximum {
        Some(max) => wanted.min(max),
        None => wanted,
    };
    if budget.current.is_some_and(|cur| cur < target) {
        budget.current = Some(target);
        let _ = setrlimit(Resource::Nofile, budget);
    }
}

pub(crate) fn open_root_dir(path: &Path) -> Result<OwnedFd, String> {
    openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn protects_service_stores(folder: &Rc<RealFolder>) -> bool {
    folder.inner.borrow().protect_service_stores
}

pub(crate) fn make_real_folder_cap(
    heap: &Heap,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    root_fd: BorrowedFd<'_>,
    cap: Capability,
    protect_service_stores: bool,
    ty: u32,
) -> Result<Value, HostError> {
    open_folders.reserve(
        mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
        "too many folders open at once",
    )?;
    let fd = match fcntl_dupfd_cloexec(root_fd, 0) {
        Ok(fd) => fd,
        Err(_) => {
            open_folders.release();
            return Err(HostError::Bug {
                reason: "too many folders open at once",
                detail: None,
            });
        }
    };
    let folder = RealFolder {
        inner: RefCell::new(RealFolderInner {
            fd,
            pending: false,
            forbidden: false,
            protect_service_stores,
            parent: None,
            prefix: String::new(),
        }),
        open_folders: std::sync::Arc::clone(open_folders),
    };
    let cap_obj = crate::FolderCap::Real(Rc::new(folder));
    Ok(heap.alloc_capability(cap, ty, Rc::new(cap_obj))?)
}

fn directory_flags() -> OFlags {
    #[cfg(target_os = "linux")]
    {
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
}

fn mode_flags(mode: PathMode) -> OFlags {
    let common = OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    match mode {
        PathMode::Write => OFlags::WRONLY | OFlags::CREATE | common,
        PathMode::Append => OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | common,
        _ => OFlags::RDONLY | common,
    }
}

fn check_kind(mode: PathMode, st: &Stat, trailing_slash: bool) -> Result<(), FileProblem> {
    let ft = FileType::from_raw_mode(st.st_mode);
    if (matches!(
        mode,
        PathMode::Folder | PathMode::MakeFolder | PathMode::StrictParent
    ) || trailing_slash)
        && ft != FileType::Directory
    {
        return Err(FileProblem::failed("not a folder"));
    }
    if matches!(mode, PathMode::Read | PathMode::Write | PathMode::Append)
        && ft == FileType::Directory
    {
        return Err(FileProblem::failed("is a folder"));
    }
    if matches!(mode, PathMode::Read | PathMode::Write | PathMode::Append)
        && ft != FileType::RegularFile
    {
        return Err(FileProblem::failed("not a regular file"));
    }
    Ok(())
}

fn step(steps: &mut u32) -> Result<(), FileProblem> {
    if u64::from(*steps) == MO_LIMIT_PATH_STEPS {
        return Err(FileProblem::failed("MO_LIMIT_PATH_STEPS"));
    }
    *steps += 1;
    Ok(())
}

struct Ancestor {
    dev: u64,
    ino: u64,
    name: String,
}

fn replay(
    root: BorrowedFd<'_>,
    ancestors: &[Ancestor],
    steps: &mut u32,
) -> Result<Option<OwnedFd>, FileProblem> {
    let mut current: Option<OwnedFd> = None;
    for anc in ancestors {
        step(steps)?;
        let cur_fd = current.as_ref().map_or(root, |f| f.as_fd());
        let next = openat(
            cur_fd,
            anc.name.as_str(),
            directory_flags() | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| FileProblem::failed("changed while being used"))?;
        let st = fstat(&next).map_err(|_| FileProblem::failed("changed while being used"))?;
        if st.st_dev as u64 != anc.dev || st.st_ino as u64 != anc.ino {
            return Err(FileProblem::failed("changed while being used"));
        }
        current = Some(next);
    }
    Ok(current)
}

#[cfg(target_os = "linux")]
fn openat2_beneath(root: BorrowedFd<'_>, path: &str, links: bool) -> Result<OwnedFd, Errno> {
    use rustix::fs::{ResolveFlags, openat2};
    let resolve = ResolveFlags::BENEATH
        | ResolveFlags::NO_MAGICLINKS
        | if links {
            ResolveFlags::empty()
        } else {
            ResolveFlags::NO_SYMLINKS
        };
    loop {
        match openat2(
            root,
            path,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            resolve,
        ) {
            Err(Errno::INTR) => continue,
            other => return other,
        }
    }
}

#[cfg(target_os = "linux")]
fn resolve_kernel(
    resolver: &mut ResolverState,
    root: BorrowedFd<'_>,
    path: &str,
    mode: PathMode,
    steps: &mut u32,
    protected: Option<&ProtectedStoreIds>,
) -> Option<Result<PathResult, FileProblem>> {
    if !resolver.kernel_probed {
        match openat2_beneath(root, ".", false) {
            Ok(_) => resolver.kernel_available = true,
            Err(Errno::NOSYS | Errno::INVAL | Errno::PERM) => resolver.kernel_available = false,
            Err(_) => resolver.kernel_available = true,
        }
        resolver.kernel_probed = true;
    }
    if !resolver.kernel_available || mode == PathMode::MakeFolder {
        return None;
    }

    let mut leaf_name = String::new();
    let lookup_owned: String;
    let lookup: &str = if matches!(mode, PathMode::Remove | PathMode::StrictParent) {
        let base = if path.is_empty() { "." } else { path };
        if let Some(slash) = base.rfind('/') {
            leaf_name = base[slash + 1..].to_string();
            lookup_owned = base[..slash].to_string();
            &lookup_owned
        } else {
            leaf_name = base.to_string();
            "."
        }
    } else if path.is_empty() {
        "."
    } else {
        path
    };

    let mut opened = openat2_beneath(root, lookup, false);
    if let Err(Errno::LOOP) = opened {
        if mode == PathMode::StrictParent {
            return Some(Err(FileProblem::not_allowed(true)));
        }
        match resolve_portable_checked(root, lookup, PathMode::Exists, steps, protected) {
            Err(p) if p.status == crate::files_common::FileStatus::NotFound => return None,
            Err(p) => return Some(Err(p)),
            Ok(_checked) => {
                opened = openat2_beneath(root, lookup, true);
            }
        }
    }

    let mut fd = match opened {
        Ok(fd) => fd,
        Err(Errno::XDEV) => return Some(Err(FileProblem::not_allowed(true))),
        Err(_) => return None,
    };

    let stat = if mode == PathMode::Remove {
        statat(&fd, leaf_name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
    } else {
        fstat(&fd)
    };
    let st = match stat {
        Ok(st) => st,
        Err(e) => return Some(Err(errno_to_problem(e))),
    };
    if let Some(guard) = protected
        && (guard.matches_stat(&st)
            || (mode == PathMode::Remove && guard.fd_is_protected(fd.as_fd())))
    {
        return Some(Err(FileProblem::not_allowed(true)));
    }
    if let Err(p) = check_kind(mode, &st, false) {
        return Some(Err(p));
    }

    if matches!(mode, PathMode::Read | PathMode::Write | PathMode::Append) {
        let proc_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let Ok(actual) = openat(
            CWD,
            proc_path.as_str(),
            mode_flags(mode) & !OFlags::CREATE,
            Mode::empty(),
        ) else {
            return None;
        };
        let reopened = match fstat(&actual) {
            Ok(s) => s,
            Err(e) => return Some(Err(errno_to_problem(e))),
        };
        if reopened.st_dev != st.st_dev || reopened.st_ino != st.st_ino {
            return Some(Err(FileProblem::failed("changed while being used")));
        }
        fd = actual;
    }

    Some(Ok(PathResult {
        fd,
        name: leaf_name,
        stat: st,
    }))
}

fn resolve_portable_checked(
    root: BorrowedFd<'_>,
    path: &str,
    mode: PathMode,
    steps: &mut u32,
    protected: Option<&ProtectedStoreIds>,
) -> Result<PathResult, FileProblem> {
    let max_path = MO_LIMIT_HOST_PATH_SIZE as usize;
    let mut ancestors: Vec<Ancestor> = Vec::new();
    let mut name_bytes: usize = 0;
    let mut current: Option<OwnedFd> = None;
    let mut pending: Vec<u8> = path.as_bytes().to_vec();
    let mut at: usize = 0;
    let mut links: u32 = 0;
    let mut races: u32 = 0;
    let mut trailing_slash = false;

    loop {
        step(steps)?;
        while at < pending.len() && pending[at] == b'/' {
            at += 1;
        }
        if at == pending.len() {
            if mode == PathMode::StrictParent {
                return Err(FileProblem::failed("is a folder"));
            }
            let cur_fd = current.as_ref().map_or(root, |f| f.as_fd());
            let fd = fcntl_dupfd_cloexec(cur_fd, 0).map_err(errno_to_problem)?;
            let st = fstat(&fd).map_err(errno_to_problem)?;
            if let Some(guard) = protected
                && guard.matches_stat(&st)
            {
                return Err(FileProblem::not_allowed(true));
            }
            check_kind(mode, &st, trailing_slash)?;
            return Ok(PathResult {
                fd,
                name: ".".to_string(),
                stat: st,
            });
        }

        let mut end = at;
        while end < pending.len() && pending[end] != b'/' {
            end += 1;
        }
        let component_bytes = &pending[at..end];
        let mut next = end;
        while next < pending.len() && pending[next] == b'/' {
            next += 1;
        }
        let is_final = next == pending.len();
        if is_final && end < pending.len() && pending[end] == b'/' {
            trailing_slash = true;
        }

        if component_bytes == b"." {
            at = next;
            continue;
        }

        if component_bytes == b".." {
            let popped = ancestors
                .pop()
                .ok_or_else(|| FileProblem::not_allowed(true))?;
            name_bytes -= popped.name.len() + 1;
            while next + 2 <= pending.len()
                && pending[next] == b'.'
                && pending[next + 1] == b'.'
                && (next + 2 == pending.len() || pending[next + 2] == b'/')
            {
                let popped = ancestors
                    .pop()
                    .ok_or_else(|| FileProblem::not_allowed(true))?;
                step(steps)?;
                name_bytes -= popped.name.len() + 1;
                next += 2;
                while next < pending.len() && pending[next] == b'/' {
                    next += 1;
                }
            }
            current = replay(root, &ancestors, steps)?;
            at = next;
            continue;
        }

        let cur_fd = current.as_ref().map_or(root, |f| f.as_fd());

        if is_final && mode == PathMode::StrictParent {
            if trailing_slash {
                return Err(FileProblem::failed("not a folder"));
            }
            let fd = fcntl_dupfd_cloexec(cur_fd, 0).map_err(errno_to_problem)?;
            let st = fstat(&fd).map_err(errno_to_problem)?;
            check_kind(mode, &st, false)?;
            let name = String::from_utf8(component_bytes.to_vec())
                .map_err(|_| FileProblem::failed("invalid path"))?;
            return Ok(PathResult { fd, name, stat: st });
        }

        let mut stat_res = statat(cur_fd, component_bytes, AtFlags::SYMLINK_NOFOLLOW);
        if let Some(guard) = protected
            && guard.step_is_protected(cur_fd, component_bytes, stat_res.as_ref().ok())
        {
            return Err(FileProblem::not_allowed(true));
        }
        let mut missing = matches!(stat_res, Err(Errno::NOENT));
        if missing && mode == PathMode::MakeFolder {
            match mkdirat(cur_fd, component_bytes, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(errno_to_problem(e)),
            }
            stat_res = statat(cur_fd, component_bytes, AtFlags::SYMLINK_NOFOLLOW);
            missing = false;
        }

        let creating = missing && is_final && matches!(mode, PathMode::Write | PathMode::Append);
        if creating && trailing_slash {
            return Err(FileProblem::failed("not a folder"));
        }
        let st_opt = match stat_res {
            Ok(st) => Some(st),
            Err(_) if creating => None,
            Err(e) => return Err(errno_to_problem(e)),
        };

        if let Some(st) = st_opt
            && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
            && !(is_final && mode == PathMode::Remove)
        {
            if mode == PathMode::StrictParent {
                return Err(FileProblem::not_allowed(true));
            }
            if u64::from(links) == MO_LIMIT_PATH_LINKS {
                return Err(FileProblem::failed("too many links"));
            }
            let target = match readlinkat(cur_fd, component_bytes, Vec::new()) {
                Ok(t) => t,
                Err(Errno::INVAL) if u64::from(races) < MO_LIMIT_PATH_LINKS => {
                    races += 1;
                    continue;
                }
                Err(e) => return Err(errno_to_problem(e)),
            };
            links += 1;
            let target_bytes = target.as_bytes();
            if target_bytes.is_empty() || target_bytes[0] == b'/' {
                return Err(FileProblem::not_allowed(true));
            }
            let rest = &pending[next..];
            let sep = usize::from(!rest.is_empty());
            if target_bytes.len() + sep + rest.len() >= max_path {
                return Err(FileProblem::failed("path too long"));
            }
            let mut next_pending = Vec::with_capacity(target_bytes.len() + sep + rest.len());
            next_pending.extend_from_slice(target_bytes);
            if sep != 0 {
                next_pending.push(b'/');
                next_pending.extend_from_slice(rest);
            }
            pending = next_pending;
            at = 0;
            continue;
        }

        if let Some(st) = st_opt {
            if !is_final && FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                return Err(FileProblem::failed("not a folder"));
            }
            if is_final && !creating {
                check_kind(mode, &st, trailing_slash)?;
                if matches!(mode, PathMode::Remove | PathMode::Exists) {
                    let fd = fcntl_dupfd_cloexec(cur_fd, 0).map_err(errno_to_problem)?;
                    let name = String::from_utf8(component_bytes.to_vec())
                        .map_err(|_| FileProblem::failed("invalid path"))?;
                    return Ok(PathResult { fd, name, stat: st });
                }
            }
        }

        let mut open_flags = if is_final {
            if matches!(mode, PathMode::Folder | PathMode::MakeFolder) {
                directory_flags()
            } else {
                mode_flags(mode)
            }
        } else {
            directory_flags()
        };
        if creating {
            open_flags |= OFlags::EXCL;
        }

        let fd = match openat(
            cur_fd,
            component_bytes,
            open_flags | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o666),
        ) {
            Ok(fd) => fd,
            Err(Errno::LOOP) if mode == PathMode::StrictParent => {
                return Err(FileProblem::not_allowed(true));
            }
            Err(e)
                if (matches!(e, Errno::LOOP | Errno::NOTDIR)
                    || (creating && e == Errno::EXIST))
                    && u64::from(races) < MO_LIMIT_PATH_LINKS =>
            {
                races += 1;
                continue;
            }
            Err(e) => return Err(errno_to_problem(e)),
        };

        let st = fstat(&fd).map_err(errno_to_problem)?;
        if is_final {
            if let Some(guard) = protected
                && guard.matches_stat(&st)
            {
                return Err(FileProblem::not_allowed(true));
            }
            check_kind(mode, &st, trailing_slash)?;
            let name = String::from_utf8_lossy(component_bytes).into_owned();
            return Ok(PathResult { fd, name, stat: st });
        }

        let comp_len = component_bytes.len();
        if ancestors.len() == max_path / 2 || comp_len + 1 > max_path - name_bytes {
            return Err(FileProblem::failed("path too long"));
        }
        let comp_str = String::from_utf8(component_bytes.to_vec())
            .map_err(|_| FileProblem::failed("invalid path"))?;
        ancestors.push(Ancestor {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            name: comp_str,
        });
        name_bytes += comp_len + 1;
        current = Some(fd);
        at = next;
    }
}

pub(crate) fn resolve(
    resolver: &mut ResolverState,
    root: BorrowedFd<'_>,
    path: &str,
    mode: PathMode,
) -> Result<PathResult, FileProblem> {
    resolve_checked(resolver, root, path, mode, false)
}

pub(crate) fn resolve_checked(
    resolver: &mut ResolverState,
    root: BorrowedFd<'_>,
    path: &str,
    mode: PathMode,
    protect_service_stores: bool,
) -> Result<PathResult, FileProblem> {
    #[cfg(not(target_os = "linux"))]
    let _ = resolver;
    if path.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
        return Err(FileProblem::failed("path too long"));
    }
    let protected = protect_service_stores.then(|| ProtectedStoreIds::collect(root));
    let mut steps = 0u32;
    #[cfg(target_os = "linux")]
    if !resolver.force_fallback
        && let Some(res) =
            resolve_kernel(resolver, root, path, mode, &mut steps, protected.as_ref())
    {
        return match res {
            Ok(resolved)
                if protected
                    .as_ref()
                    .is_some_and(|guard| guard.result_is_protected(mode, &resolved)) =>
            {
                Err(FileProblem::not_allowed(true))
            }
            other => other,
        };
    }
    let resolved = resolve_portable_checked(root, path, mode, &mut steps, protected.as_ref())?;
    if protected
        .as_ref()
        .is_some_and(|guard| guard.result_is_protected(mode, &resolved))
    {
        return Err(FileProblem::not_allowed(true));
    }
    Ok(resolved)
}

pub(crate) fn dir_fd_path(dir_fd: BorrowedFd<'_>, verify_identity: bool) -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let raw_bytes: Vec<u8> = {
            #[cfg(target_os = "linux")]
            {
                let proc_link = format!("/proc/self/fd/{}", dir_fd.as_raw_fd());
                let raw = readlinkat(CWD, proc_link.as_str(), Vec::new()).ok()?;
                raw.into_bytes()
            }
            #[cfg(target_os = "macos")]
            {
                let raw = rustix::fs::getpath(dir_fd).ok()?;
                raw.into_bytes()
            }
        };
        if raw_bytes.is_empty() || raw_bytes.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
            return None;
        }
        let path = String::from_utf8(raw_bytes).ok()?;
        if verify_identity {
            let dir_st = fstat(dir_fd).ok()?;
            let path_st = statat(CWD, path.as_str(), AtFlags::empty()).ok()?;
            if dir_st.st_dev != path_st.st_dev || dir_st.st_ino != path_st.st_ino {
                return None;
            }
        }
        Some(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (dir_fd, verify_identity);
        None
    }
}

pub(crate) fn resolve_folder_root(
    resolver: &mut ResolverState,
    folder: &Rc<RealFolder>,
) -> Result<OwnedFd, FileProblem> {
    let mut pending_chain: Vec<Rc<RealFolder>> = Vec::new();
    let mut cur = Rc::clone(folder);
    loop {
        let next_parent = {
            let inner = cur.inner.borrow();
            if inner.forbidden {
                return Err(FileProblem::not_allowed(false));
            }
            if !inner.pending {
                None
            } else {
                #[expect(
                    clippy::expect_used,
                    reason = "pending folders always retain their parent reference until resolved"
                )]
                let parent = inner
                    .parent
                    .as_ref()
                    .expect("pending folder retains parent")
                    .clone();
                Some(parent)
            }
        };
        match next_parent {
            None => break,
            Some(p) => {
                pending_chain.push(cur);
                cur = p;
            }
        }
    }

    let (mut fd, mut cur_protect) = {
        let inner = cur.inner.borrow();
        (
            fcntl_dupfd_cloexec(&inner.fd, 0).map_err(errno_to_problem)?,
            inner.protect_service_stores,
        )
    };

    while let Some(node) = pending_chain.pop() {
        let prefix = node.inner.borrow().prefix.clone();
        if prefix.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
            return Err(FileProblem::failed("path too long"));
        }
        if cur_protect && is_reserved_service_store_path(&prefix) {
            return Err(FileProblem::not_allowed(true));
        }
        let resolved =
            resolve_checked(resolver, fd.as_fd(), &prefix, PathMode::Folder, cur_protect)?;
        let stayed_at_root = cur_protect
            && fstat(fd.as_fd())
                .ok()
                .is_some_and(|root_st| stat_identity(&root_st) == stat_identity(&resolved.stat));
        let next_fd = fcntl_dupfd_cloexec(&resolved.fd, 0).map_err(errno_to_problem)?;
        {
            let mut inner = node.inner.borrow_mut();
            inner.fd = resolved.fd;
            inner.pending = false;
            inner.parent = None;
            inner.protect_service_stores = stayed_at_root;
        }
        cur_protect = stayed_at_root;
        fd = next_fd;
    }
    Ok(fd)
}

fn flock_fd(
    fd: BorrowedFd<'_>,
    op: FlockOperation,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), FileProblem> {
    let nonblocking_op = match op {
        FlockOperation::LockShared => Some(FlockOperation::NonBlockingLockShared),
        FlockOperation::LockExclusive => Some(FlockOperation::NonBlockingLockExclusive),
        _ => None,
    };
    if let (Some(nb_op), Some(flag)) = (nonblocking_op, cancel) {
        let mut sleep_ms = 1u64;
        loop {
            if flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err(FileProblem::failed("file lock cancelled"));
            }
            match flock(fd, nb_op) {
                Ok(()) => return Ok(()),
                Err(Errno::INTR) => continue,
                Err(Errno::WOULDBLOCK) => {
                    std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                    sleep_ms = (sleep_ms * 2).min(10);
                }
                Err(e) => return Err(errno_to_problem(e)),
            }
        }
    }
    loop {
        match flock(fd, op) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(errno_to_problem(e)),
        }
    }
}

fn sync_fd(fd: BorrowedFd<'_>) -> Result<(), FileProblem> {
    #[cfg(target_os = "macos")]
    {
        match rustix::fs::fcntl_fullfsync(fd) {
            Ok(()) => return Ok(()),
            Err(Errno::NOTSUP | Errno::INVAL | Errno::NOTTY) => {}
            Err(e) => return Err(errno_to_problem(e)),
        }
    }
    loop {
        match rustix::fs::fsync(fd) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(errno_to_problem(e)),
        }
    }
}

fn sync_dir(dir_fd: BorrowedFd<'_>) -> Result<(), FileProblem> {
    let syncable = openat(
        dir_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(errno_to_problem)?;
    sync_fd(syncable.as_fd())
}

fn open_strict_leaf(
    parent_fd: BorrowedFd<'_>,
    leaf: &str,
    access: OFlags,
) -> Result<(OwnedFd, bool), FileProblem> {
    let common = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    for _attempt in 0..4 {
        match statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let ft = FileType::from_raw_mode(st.st_mode);
                if ft == FileType::Symlink {
                    return Err(FileProblem::not_allowed(true));
                }
                if ft == FileType::Directory {
                    return Err(FileProblem::failed("is a folder"));
                }
                if ft != FileType::RegularFile {
                    return Err(FileProblem::failed("not a regular file"));
                }
                let fd = match openat(parent_fd, leaf, access | common, Mode::empty()) {
                    Ok(fd) => fd,
                    Err(Errno::LOOP) => return Err(FileProblem::not_allowed(true)),
                    Err(Errno::NOENT) => continue,
                    Err(e) => return Err(errno_to_problem(e)),
                };
                let st2 = fstat(&fd).map_err(errno_to_problem)?;
                let ft2 = FileType::from_raw_mode(st2.st_mode);
                if ft2 != FileType::RegularFile {
                    return Err(FileProblem::failed(if ft2 == FileType::Directory {
                        "is a folder"
                    } else {
                        "not a regular file"
                    }));
                }
                return Ok((fd, false));
            }
            Err(Errno::NOENT) => {
                match openat(
                    parent_fd,
                    leaf,
                    access | OFlags::CREATE | OFlags::EXCL | common,
                    Mode::from_raw_mode(0o644),
                ) {
                    Ok(fd) => return Ok((fd, true)),
                    Err(Errno::EXIST) => continue,
                    Err(Errno::LOOP) => return Err(FileProblem::not_allowed(true)),
                    Err(e) => return Err(errno_to_problem(e)),
                }
            }
            Err(e) => return Err(errno_to_problem(e)),
        }
    }
    Err(FileProblem::failed("changed while being used"))
}

fn write_all_fd(fd: BorrowedFd<'_>, bytes: &[u8], append: bool) -> Result<(), FileProblem> {
    if !append {
        loop {
            match ftruncate(fd, 0) {
                Ok(()) => break,
                Err(Errno::INTR) => continue,
                Err(e) => return Err(errno_to_problem(e)),
            }
        }
    }
    let mut at = 0usize;
    while at < bytes.len() {
        match write(fd, &bytes[at..]) {
            Ok(0) => return Err(errno_to_problem(Errno::IO)),
            Ok(n) => at += n,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(errno_to_problem(e)),
        }
    }
    Ok(())
}

fn read_all_fd(
    heap: &Heap,
    types: &TypeTable,
    fd: BorrowedFd<'_>,
    as_text: bool,
    result_ty: u32,
    path_val: &Value,
) -> Result<Value, HostError> {
    let mut scratch = ScratchGuard::new(heap.budget());
    let mut bytes = Vec::new();
    let max_bytes = MO_LIMIT_VALUE_BYTES as usize;
    let mut chunk = [0u8; 8192];

    loop {
        if bytes.len() == max_bytes {
            let mut extra = [0u8; 1];
            match read(fd, &mut extra) {
                Ok(0) => break,
                Ok(_) => {
                    return Err(HostError::OutOfMemory {
                        value_bytes_limit: true,
                    });
                }
                Err(Errno::INTR) => continue,
                Err(e) => {
                    return make_file_error(heap, types, result_ty, path_val, errno_to_problem(e));
                }
            }
        }
        let room = (max_bytes - bytes.len()).min(chunk.len());
        match read(fd, &mut chunk[..room]) {
            Ok(0) => break,
            Ok(n) => {
                scratch.charge(n)?;
                bytes.extend_from_slice(&chunk[..n]);
            }
            Err(Errno::INTR) => continue,
            Err(e) => {
                return make_file_error(heap, types, result_ty, path_val, errno_to_problem(e));
            }
        }
    }
    drop(scratch);

    if as_text {
        match String::from_utf8(bytes) {
            Ok(s) => {
                let v = heap.alloc_text(s)?;
                make_file_ok(heap, types, result_ty, v)
            }
            Err(_) => make_file_error(heap, types, result_ty, path_val, FileProblem::not_text()),
        }
    } else {
        let v = heap.alloc_bytes(bytes)?;
        make_file_ok(heap, types, result_ty, v)
    }
}

fn inspect_listing_entry(
    dir_fd: BorrowedFd<'_>,
    entry_name: &std::ffi::CStr,
) -> Result<Option<(String, EntryKind)>, FileProblem> {
    let raw_name = entry_name.to_bytes();
    if raw_name == b"." || raw_name == b".." {
        return Ok(None);
    }
    let st = match statat(dir_fd, entry_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(errno_to_problem(e)),
    };
    let Ok(name_str) = std::str::from_utf8(raw_name) else {
        return Err(FileProblem::failed(
            "folder contains a name that is not text",
        ));
    };
    let kind = match FileType::from_raw_mode(st.st_mode) {
        FileType::RegularFile => EntryKind::File,
        FileType::Directory => EntryKind::Folder,
        FileType::Symlink => EntryKind::Link,
        _ => EntryKind::Other,
    };
    Ok(Some((name_str.to_string(), kind)))
}

fn real_listing(
    heap: &Heap,
    types: &TypeTable,
    fd: BorrowedFd<'_>,
    hide_service_stores: bool,
    result_ty: u32,
    path_val: &Value,
) -> Result<Value, HostError> {
    let copy = match openat(
        fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(c) => c,
        Err(e) => return make_file_error(heap, types, result_ty, path_val, errno_to_problem(e)),
    };

    let mut items: Vec<(String, EntryKind)> = Vec::new();
    let mut scratch = ScratchGuard::new(heap.budget());

    #[cfg(target_os = "linux")]
    {
        let mut buf: Vec<MaybeUninit<u8>> = Vec::with_capacity(8192);
        buf.resize_with(8192, MaybeUninit::uninit);

        'read: loop {
            let mut need_grow = false;
            {
                let mut iter = RawDir::new(&copy, &mut buf[..]);
                while let Some(entry_res) = iter.next() {
                    let entry = match entry_res {
                        Ok(e) => e,
                        Err(Errno::INVAL) => {
                            need_grow = true;
                            break;
                        }
                        Err(e) => {
                            return make_file_error(
                                heap,
                                types,
                                result_ty,
                                path_val,
                                errno_to_problem(e),
                            );
                        }
                    };
                    match inspect_listing_entry(copy.as_fd(), entry.file_name()) {
                        Ok(Some((name, kind))) => {
                            if hide_service_stores && is_reserved_service_store_path(&name) {
                                continue;
                            }
                            scratch.charge(name.len() + 32)?;
                            items.push((name, kind));
                        }
                        Ok(None) => {}
                        Err(p) => return make_file_error(heap, types, result_ty, path_val, p),
                    }
                }
            }
            if need_grow {
                let new_len = buf.len().saturating_mul(2);
                if new_len > mo_def::limits::MO_LIMIT_FILE_IO_BYTES as usize {
                    return make_file_error(
                        heap,
                        types,
                        result_ty,
                        path_val,
                        FileProblem::failed("directory entry exceeds buffer limit"),
                    );
                }
                scratch.charge(new_len - buf.len())?;
                buf.resize_with(new_len, MaybeUninit::uninit);
                continue 'read;
            }
            break;
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut dir = match rustix::fs::Dir::read_from(&copy) {
            Ok(d) => d,
            Err(e) => {
                return make_file_error(heap, types, result_ty, path_val, errno_to_problem(e));
            }
        };
        while let Some(entry_res) = dir.read() {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    return make_file_error(heap, types, result_ty, path_val, errno_to_problem(e));
                }
            };
            match inspect_listing_entry(copy.as_fd(), entry.file_name()) {
                Ok(Some((name, kind))) => {
                    if hide_service_stores && is_reserved_service_store_path(&name) {
                        continue;
                    }
                    scratch.charge(name.len() + 32)?;
                    items.push((name, kind));
                }
                Ok(None) => {}
                Err(p) => return make_file_error(heap, types, result_ty, path_val, p),
            }
        }
    }

    drop(scratch);
    make_names_or_entries(heap, types, result_ty, items)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal host file helper forwards VM and host state"
)]
fn narrow_real_folder(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    original: &Rc<RealFolder>,
    op: HostOpId,
    result_ty: u32,
    path_res: Result<String, FileProblem>,
) -> Result<Value, HostError> {
    if u64::from(open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
        return Err(HostError::Bug {
            reason: "too many folders open at once",
            detail: None,
        });
    }
    let readonly = op == HostOpId::FilesReadOnly;
    let (orig_pending, orig_forbidden, orig_protect) = {
        let inner = original.inner.borrow();
        (inner.pending, inner.forbidden, inner.protect_service_stores)
    };

    let mut resolved_fd: Option<OwnedFd> = None;
    let mut pending = orig_pending || !readonly;
    let mut containment = false;
    let mut stayed_at_protected_root = orig_protect && readonly;

    if !orig_forbidden {
        match &path_res {
            Err(p) => {
                containment = p.containment;
            }
            Ok(path) if orig_protect && !readonly && is_reserved_service_store_path(path) => {
                containment = true;
            }
            Ok(path) => match resolve_folder_root(resolver, original) {
                Ok(parent_fd) => {
                    let parent_protect = protects_service_stores(original);
                    if readonly {
                        resolved_fd = Some(parent_fd);
                        pending = false;
                        stayed_at_protected_root = parent_protect;
                    } else {
                        match resolve_checked(
                            resolver,
                            parent_fd.as_fd(),
                            path,
                            PathMode::Folder,
                            parent_protect,
                        ) {
                            Ok(r) => {
                                stayed_at_protected_root = parent_protect
                                    && fstat(parent_fd.as_fd()).ok().is_some_and(|root_st| {
                                        stat_identity(&root_st) == stat_identity(&r.stat)
                                    });
                                resolved_fd = Some(r.fd);
                                pending = false;
                            }
                            Err(p) => {
                                containment = p.containment;
                            }
                        }
                    }
                }
                Err(p) => {
                    containment = p.containment;
                }
            },
        }
    }

    let fd = match resolved_fd {
        Some(fd) => fd,
        None => {
            let inner = original.inner.borrow();
            fcntl_dupfd_cloexec(&inner.fd, 0).map_err(|_| HostError::Bug {
                reason: "too many folders open at once",
                detail: None,
            })?
        }
    };

    let forbidden = orig_forbidden || containment;
    let protect_service_stores = if pending {
        orig_protect && path_res.as_ref().is_ok_and(String::is_empty)
    } else {
        stayed_at_protected_root
    };
    let prefix = if pending && !readonly {
        path_res.unwrap_or_default()
    } else {
        String::new()
    };

    let reservation = crate::HandleReservation::acquire(
        open_folders,
        mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
        "too many folders open at once",
    )?;
    let new_folder = RealFolder {
        inner: RefCell::new(RealFolderInner {
            fd,
            pending,
            forbidden,
            protect_service_stores,
            parent: if pending {
                Some(Rc::clone(original))
            } else {
                None
            },
            prefix,
        }),
        open_folders: reservation.retain(),
    };

    #[expect(
        clippy::expect_used,
        reason = "verified bytecode guarantees narrowed result is a capability type"
    )]
    let cap_kind = types
        .get(result_ty)
        .capability
        .expect("narrowed result is capability");
    let cap_obj = crate::FolderCap::Real(Rc::new(new_folder));
    Ok(heap.alloc_capability(cap_kind, result_ty, Rc::new(cap_obj))?)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal host file helper forwards VM and host state"
)]
fn real_write_bytes_or_open(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    open_files: &std::sync::Arc<crate::HandleCounter>,
    folder: &Rc<RealFolder>,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
    path_res: Result<String, FileProblem>,
) -> Result<Value, HostError> {
    let path = match path_res {
        Ok(p) => p,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };
    if protects_service_stores(folder) && is_reserved_service_store_path(&path) {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[1],
            FileProblem::not_allowed(true),
        );
    }
    let root_fd = match resolve_folder_root(resolver, folder) {
        Ok(fd) => fd,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };
    if path.is_empty() {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[1],
            FileProblem::failed("is a folder"),
        );
    }
    let resolved = match resolve_checked(
        resolver,
        root_fd.as_fd(),
        &path,
        PathMode::StrictParent,
        protects_service_stores(folder),
    ) {
        Ok(r) => r,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };
    let parent_fd = resolved.fd;
    let leaf = resolved.name;

    if op == HostOpId::FilesOpen {
        match statat(&parent_fd, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let ft = FileType::from_raw_mode(st.st_mode);
                if ft == FileType::Symlink {
                    return make_file_error(
                        heap,
                        types,
                        result_ty,
                        &args[1],
                        FileProblem::not_allowed(true),
                    );
                }
                if ft == FileType::Directory {
                    return make_file_error(
                        heap,
                        types,
                        result_ty,
                        &args[1],
                        FileProblem::failed("is a folder"),
                    );
                }
                if ft != FileType::RegularFile {
                    return make_file_error(
                        heap,
                        types,
                        result_ty,
                        &args[1],
                        FileProblem::failed("not a regular file"),
                    );
                }
            }
            Err(Errno::NOENT) => {}
            Err(e) => {
                return make_file_error(heap, types, result_ty, &args[1], errno_to_problem(e));
            }
        }
        if u64::from(open_files.get()) >= MO_LIMIT_OPEN_FILES {
            return Err(HostError::Bug {
                reason: "too many files open at once",
                detail: None,
            });
        }
    }

    let access = if op == HostOpId::FilesOpen {
        OFlags::RDWR
    } else {
        OFlags::WRONLY
    };
    let (file_fd, created) = match open_strict_leaf(parent_fd.as_fd(), &leaf, access) {
        Ok(pair) => pair,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };

    if op == HostOpId::FilesWriteBytes {
        let res = write_all_fd(file_fd.as_fd(), args[2].as_bytes(), false);
        drop(file_fd);
        let res = match res {
            Ok(()) if created => sync_dir(parent_fd.as_fd()),
            other => other,
        };
        return match res {
            Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
            Err(p) => make_file_error(heap, types, result_ty, &args[1], p),
        };
    }

    if created && let Err(p) = sync_dir(parent_fd.as_fd()) {
        return make_file_error(heap, types, result_ty, &args[1], p);
    }
    drop(parent_fd);

    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let file_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let reservation = crate::HandleReservation::acquire(
        open_files,
        mo_def::limits::MO_LIMIT_OPEN_FILES,
        "too many files open at once",
    )?;
    let handle = crate::OpenFileCap::Real(RealOpenFile {
        fd: file_fd,
        path: args[1].clone(),
        read_only: false,
        open_files: reservation.retain(),
    });
    let cap_val = heap.alloc_capability(Capability::File, file_ty, Rc::new(handle))?;
    make_file_ok(heap, types, result_ty, cap_val)
}

fn real_rename(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    folder: &Rc<RealFolder>,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let from_path = match normalize_path(args[1].as_text().as_bytes()) {
        Ok(p) => p,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };
    let to_path = match normalize_path(args[2].as_text().as_bytes()) {
        Ok(p) => p,
        Err(p) => return make_file_error(heap, types, result_ty, &args[2], p),
    };
    if protects_service_stores(folder) {
        if is_reserved_service_store_path(&from_path) {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                FileProblem::not_allowed(true),
            );
        }
        if is_reserved_service_store_path(&to_path) {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[2],
                FileProblem::not_allowed(true),
            );
        }
    }
    let root_fd = match resolve_folder_root(resolver, folder) {
        Ok(fd) => fd,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };
    if from_path.is_empty() {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[1],
            FileProblem::failed("is a folder"),
        );
    }
    let from_res = match resolve_checked(
        resolver,
        root_fd.as_fd(),
        &from_path,
        PathMode::StrictParent,
        protects_service_stores(folder),
    ) {
        Ok(r) => r,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };
    let from_st = match statat(
        &from_res.fd,
        from_res.name.as_str(),
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(st) => st,
        Err(e) => return make_file_error(heap, types, result_ty, &args[1], errno_to_problem(e)),
    };
    match FileType::from_raw_mode(from_st.st_mode) {
        FileType::Symlink => {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                FileProblem::not_allowed(true),
            );
        }
        FileType::Directory => {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                FileProblem::failed("is a folder"),
            );
        }
        FileType::RegularFile => {}
        _ => {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                FileProblem::failed("not a regular file"),
            );
        }
    }

    if to_path.is_empty() {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[2],
            FileProblem::failed("is a folder"),
        );
    }
    let to_res = match resolve_checked(
        resolver,
        root_fd.as_fd(),
        &to_path,
        PathMode::StrictParent,
        protects_service_stores(folder),
    ) {
        Ok(r) => r,
        Err(p) => return make_file_error(heap, types, result_ty, &args[2], p),
    };
    match statat(&to_res.fd, to_res.name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode) {
            FileType::Symlink => {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &args[2],
                    FileProblem::not_allowed(true),
                );
            }
            FileType::Directory => {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &args[2],
                    FileProblem::failed("is a folder"),
                );
            }
            FileType::RegularFile => {}
            _ => {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &args[2],
                    FileProblem::failed("not a regular file"),
                );
            }
        },
        Err(Errno::NOENT) => {}
        Err(e) => return make_file_error(heap, types, result_ty, &args[2], errno_to_problem(e)),
    }

    if let Err(e) = renameat(
        &from_res.fd,
        from_res.name.as_str(),
        &to_res.fd,
        to_res.name.as_str(),
    ) {
        return make_file_error(heap, types, result_ty, &args[2], errno_to_problem(e));
    }
    if let Err(p) = sync_dir(to_res.fd.as_fd()) {
        return make_file_error(heap, types, result_ty, &args[2], p);
    }
    let same_dir = match (fstat(&from_res.fd), fstat(&to_res.fd)) {
        (Ok(a), Ok(b)) => a.st_dev == b.st_dev && a.st_ino == b.st_ino,
        (Err(e), _) | (_, Err(e)) => {
            return make_file_error(heap, types, result_ty, &args[2], errno_to_problem(e));
        }
    };
    if !same_dir && let Err(p) = sync_dir(from_res.fd.as_fd()) {
        return make_file_error(heap, types, result_ty, &args[2], p);
    }
    make_file_ok(heap, types, result_ty, Value::Unit)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal host file dispatch forwards VM and host state"
)]
pub(crate) fn call_real_folder(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    open_files: &std::sync::Arc<crate::HandleCounter>,
    folder: &Rc<RealFolder>,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    if op == HostOpId::FilesRename {
        return real_rename(heap, types, resolver, folder, result_ty, args);
    }
    if op == HostOpId::FilesTempFolder {
        return real_temp_folder(heap, types, resolver, folder, result_ty, &args[1]);
    }
    let path_res = if op == HostOpId::FilesReadOnly {
        Ok(String::new())
    } else {
        normalize_path(args[1].as_text().as_bytes())
    };
    if matches!(
        op,
        HostOpId::FilesReadOnly | HostOpId::FilesWithin | HostOpId::ReadfilesWithin
    ) {
        return narrow_real_folder(
            heap,
            types,
            resolver,
            open_folders,
            folder,
            op,
            result_ty,
            path_res,
        );
    }
    if matches!(op, HostOpId::FilesWriteBytes | HostOpId::FilesOpen) {
        return real_write_bytes_or_open(
            heap, types, resolver, open_files, folder, op, result_ty, args, path_res,
        );
    }

    let is_exists = matches!(op, HostOpId::FilesExists | HostOpId::ReadfilesExists);
    let mode = match op {
        HostOpId::FilesExists | HostOpId::ReadfilesExists => PathMode::Exists,
        HostOpId::FilesWriteText => PathMode::Write,
        HostOpId::FilesAppendText => PathMode::Append,
        HostOpId::FilesRemove
        | HostOpId::FilesStat
        | HostOpId::ReadfilesStat
        | HostOpId::FilesRemoveFolder
        | HostOpId::FilesRemoveAll => PathMode::Remove,
        HostOpId::FilesMakeFolder => PathMode::MakeFolder,
        HostOpId::FilesList
        | HostOpId::ReadfilesList
        | HostOpId::FilesEntries
        | HostOpId::ReadfilesEntries => PathMode::Folder,
        HostOpId::FilesReadText
        | HostOpId::ReadfilesReadText
        | HostOpId::FilesReadBytes
        | HostOpId::ReadfilesReadBytes
        | HostOpId::ReadfilesOpen => PathMode::Read,
        _ => unreachable!("unexpected real folder op {op:?}"),
    };

    let mut hide_service_stores = false;
    let resolved = path_res.and_then(|path| {
        let protect = protects_service_stores(folder);
        if protect && is_reserved_service_store_path(&path) {
            return Err(FileProblem::not_allowed(true));
        }
        let root_fd = resolve_folder_root(resolver, folder)?;
        let protect_after = protects_service_stores(folder);
        let res = resolve_checked(resolver, root_fd.as_fd(), &path, mode, protect_after)?;
        if mode == PathMode::Folder && protect_after {
            hide_service_stores = path.is_empty()
                || fstat(root_fd.as_fd())
                    .ok()
                    .is_some_and(|root_st| stat_identity(&root_st) == stat_identity(&res.stat));
        }
        Ok(res)
    });

    if is_exists {
        return Ok(Value::Bool(resolved.is_ok()));
    }
    let resolved = match resolved {
        Ok(r) => r,
        Err(p) => return make_file_error(heap, types, result_ty, &args[1], p),
    };

    match mode {
        PathMode::Read => {
            if op == HostOpId::ReadfilesOpen {
                let reservation = crate::HandleReservation::acquire(
                    open_files,
                    mo_def::limits::MO_LIMIT_OPEN_FILES,
                    "too many files open at once",
                )?;
                let ok_tag = find_case_tag(types, result_ty, "Ok");
                let file_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
                let handle = crate::OpenFileCap::Real(RealOpenFile {
                    fd: resolved.fd,
                    path: args[1].clone(),
                    read_only: true,
                    open_files: reservation.retain(),
                });
                let cap_val = heap.alloc_capability(Capability::File, file_ty, Rc::new(handle))?;
                make_file_ok(heap, types, result_ty, cap_val)
            } else {
                let as_text = matches!(op, HostOpId::FilesReadText | HostOpId::ReadfilesReadText);
                read_all_fd(
                    heap,
                    types,
                    resolved.fd.as_fd(),
                    as_text,
                    result_ty,
                    &args[1],
                )
            }
        }
        PathMode::Folder => real_listing(
            heap,
            types,
            resolved.fd.as_fd(),
            hide_service_stores,
            result_ty,
            &args[1],
        ),
        PathMode::Write | PathMode::Append => {
            let res = write_all_fd(
                resolved.fd.as_fd(),
                args[2].as_text().as_bytes(),
                mode == PathMode::Append,
            );
            match res {
                Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
                Err(p) => make_file_error(heap, types, result_ty, &args[1], p),
            }
        }
        PathMode::Remove => {
            if matches!(op, HostOpId::FilesStat | HostOpId::ReadfilesStat) {
                return match stat_fields(&resolved.stat) {
                    Ok((kind, size, mtime)) => make_stat(heap, types, result_ty, kind, size, mtime),
                    Err(problem) => make_file_error(heap, types, result_ty, &args[1], problem),
                };
            }
            if matches!(op, HostOpId::FilesRemoveFolder | HostOpId::FilesRemoveAll) {
                if resolved.name == "." || resolved.name.is_empty() {
                    return make_file_error(
                        heap,
                        types,
                        result_ty,
                        &args[1],
                        FileProblem::not_allowed(false),
                    );
                }
                let ok = make_file_ok(heap, types, result_ty, Value::Unit)?;
                let result = if op == HostOpId::FilesRemoveFolder {
                    unlinkat(&resolved.fd, resolved.name.as_str(), AtFlags::REMOVEDIR)
                        .map_err(errno_to_problem)
                } else {
                    let name = std::ffi::CString::new(resolved.name.as_str()).map_err(|_| {
                        HostError::Bug {
                            reason: "normalized file path contains NUL",
                            detail: None,
                        }
                    })?;
                    remove_tree(resolved.fd.as_fd(), &name, 0, &mut 0)
                };
                return match result {
                    Ok(()) => Ok(ok),
                    Err(problem) => make_file_error(heap, types, result_ty, &args[1], problem),
                };
            }
            if FileType::from_raw_mode(resolved.stat.st_mode) == FileType::Directory {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &args[1],
                    FileProblem::failed("is a folder"),
                );
            }
            match unlinkat(&resolved.fd, resolved.name.as_str(), AtFlags::empty()) {
                Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
                Err(e) => make_file_error(heap, types, result_ty, &args[1], errno_to_problem(e)),
            }
        }
        PathMode::MakeFolder => make_file_ok(heap, types, result_ty, Value::Unit),
        PathMode::Exists | PathMode::StrictParent => unreachable!(),
    }
}

pub(crate) fn call_real_file(
    heap: &Heap,
    types: &TypeTable,
    file: &RealOpenFile,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value, HostError> {
    match op {
        HostOpId::FilesLockShared => {
            match flock_fd(file.fd.as_fd(), FlockOperation::LockShared, cancel) {
                Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
                Err(p) => make_file_error(heap, types, result_ty, &file.path, p),
            }
        }
        HostOpId::FilesLockExclusive => {
            if file.read_only {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_allowed(false),
                );
            }
            match flock_fd(file.fd.as_fd(), FlockOperation::LockExclusive, cancel) {
                Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
                Err(p) => make_file_error(heap, types, result_ty, &file.path, p),
            }
        }
        HostOpId::FilesUnlock => match flock_fd(file.fd.as_fd(), FlockOperation::Unlock, None) {
            Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
            Err(p) => make_file_error(heap, types, result_ty, &file.path, p),
        },
        HostOpId::FilesSync => {
            if file.read_only {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_allowed(false),
                );
            }
            match sync_fd(file.fd.as_fd()) {
                Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
                Err(p) => make_file_error(heap, types, result_ty, &file.path, p),
            }
        }
        HostOpId::FilesSize => {
            let st = match fstat(&file.fd) {
                Ok(s) => s,
                Err(e) => {
                    return make_file_error(
                        heap,
                        types,
                        result_ty,
                        &file.path,
                        errno_to_problem(e),
                    );
                }
            };
            if st.st_size < 0 {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::failed("negative file size"),
                );
            }
            make_file_ok(heap, types, result_ty, Value::Int(st.st_size))
        }
        HostOpId::FilesTruncate => {
            if file.read_only {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_allowed(false),
                );
            }
            let size = args[1].as_int();
            if size < 0 {
                return Err(HostError::Bug {
                    reason: "negative file size",
                    detail: None,
                });
            }
            loop {
                match ftruncate(&file.fd, size as u64) {
                    Ok(()) => return make_file_ok(heap, types, result_ty, Value::Unit),
                    Err(Errno::INTR) => continue,
                    Err(e) => {
                        return make_file_error(
                            heap,
                            types,
                            result_ty,
                            &file.path,
                            errno_to_problem(e),
                        );
                    }
                }
            }
        }
        HostOpId::FilesWriteAt => {
            if file.read_only {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_allowed(false),
                );
            }
            let offset = args[1].as_int();
            if offset < 0 {
                return Err(HostError::Bug {
                    reason: "negative file offset",
                    detail: None,
                });
            }
            let bytes = args[2].as_bytes();
            if (bytes.len() as u64) > (i64::MAX as u64) - (offset as u64) {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    errno_to_problem(Errno::FBIG),
                );
            }
            let mut at = 0usize;
            while at < bytes.len() {
                match pwrite(&file.fd, &bytes[at..], (offset as u64) + (at as u64)) {
                    Ok(0) => {
                        return make_file_error(
                            heap,
                            types,
                            result_ty,
                            &file.path,
                            errno_to_problem(Errno::IO),
                        );
                    }
                    Ok(n) => at += n,
                    Err(Errno::INTR) => continue,
                    Err(e) => {
                        return make_file_error(
                            heap,
                            types,
                            result_ty,
                            &file.path,
                            errno_to_problem(e),
                        );
                    }
                }
            }
            make_file_ok(heap, types, result_ty, Value::Unit)
        }
        HostOpId::FilesReadAt => {
            let offset = args[1].as_int();
            let count = args[2].as_int();
            if offset < 0 {
                return Err(HostError::Bug {
                    reason: "negative file offset",
                    detail: None,
                });
            }
            if count < 0 || (count as u64) > MO_LIMIT_FILE_IO_BYTES {
                return Err(HostError::Bug {
                    reason: "read count outside 0 to the read limit",
                    detail: None,
                });
            }
            if count == 0 {
                let empty = heap.alloc_bytes(Vec::new())?;
                return make_file_ok(heap, types, result_ty, empty);
            }
            let want = count as usize;
            let mut scratch = ScratchGuard::new(heap.budget());
            scratch.charge(want)?;
            let mut buf = vec![0u8; want];
            let mut got = 0usize;
            while got < want {
                let avail = (i64::MAX as u64) - (offset as u64) - (got as u64);
                if avail == 0 {
                    break;
                }
                let remaining = want - got;
                let chunk = if (remaining as u64) < avail {
                    remaining
                } else {
                    avail as usize
                };
                match pread(
                    &file.fd,
                    &mut buf[got..got + chunk],
                    (offset as u64) + (got as u64),
                ) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(Errno::INTR) => continue,
                    Err(e) => {
                        return make_file_error(
                            heap,
                            types,
                            result_ty,
                            &file.path,
                            errno_to_problem(e),
                        );
                    }
                }
            }
            buf.truncate(got);
            drop(scratch);
            let out = heap.alloc_bytes(buf)?;
            make_file_ok(heap, types, result_ty, out)
        }
        _ => unreachable!("unexpected real file op {op:?}"),
    }
}

pub fn open_confined_file(
    root_dir: &Path,
    mount_dir: &str,
    subpath: &str,
) -> Option<(std::fs::File, u64, i64, i64)> {
    let root_fd = open_root_dir(root_dir).ok()?;
    let mut resolver = ResolverState::new();
    let mount_fd = if mount_dir.is_empty() || mount_dir == "." {
        root_fd
    } else {
        resolve(&mut resolver, root_fd.as_fd(), mount_dir, PathMode::Folder)
            .ok()?
            .fd
    };
    let res = resolve(&mut resolver, mount_fd.as_fd(), subpath, PathMode::Read).ok()?;
    let size = u64::try_from(res.stat.st_size).ok()?;
    let mtime_sec = res.stat.st_mtime;
    #[cfg(target_os = "macos")]
    let mtime_nsec = res.stat.st_mtime_nsec;
    #[cfg(not(target_os = "macos"))]
    let mtime_nsec = res.stat.st_mtime_nsec as i64;
    let file = std::fs::File::from(res.fd);
    Some((file, size, mtime_sec, mtime_nsec))
}

#[cfg(target_os = "linux")]
pub(crate) fn confined_socket(
    resolver: &mut ResolverState,
    folder: &Rc<RealFolder>,
    path: &str,
) -> Result<OwnedFd, FileProblem> {
    let relative = normalize_path(path.as_bytes())?;
    if protects_service_stores(folder) && is_reserved_service_store_path(&relative) {
        return Err(FileProblem::not_allowed(true));
    }
    let root = resolve_folder_root(resolver, folder)?;
    let protect = protects_service_stores(folder);
    let socket = openat2_beneath(root.as_fd(), &relative, true).map_err(errno_to_problem)?;
    if protect && ProtectedStoreIds::collect(root.as_fd()).fd_is_protected(socket.as_fd()) {
        return Err(FileProblem::not_allowed(true));
    }
    let stat = fstat(&socket).map_err(errno_to_problem)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Socket {
        return Err(FileProblem::failed("not a Unix socket"));
    }
    Ok(socket)
}

fn remove_tree(
    parent: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    depth: u64,
    steps: &mut u32,
) -> Result<(), FileProblem> {
    if depth >= MO_LIMIT_OPEN_FOLDERS {
        return Err(FileProblem::failed(
            "remove_all exceeds MO_LIMIT_OPEN_FOLDERS",
        ));
    }
    step(steps)?;
    let observed = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno_to_problem)?;
    if FileType::from_raw_mode(observed.st_mode) != FileType::Directory {
        return unlinkat(parent, name, AtFlags::empty()).map_err(errno_to_problem);
    }
    let child = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(errno_to_problem)?;
    let opened = fstat(&child).map_err(errno_to_problem)?;
    if opened.st_dev != observed.st_dev || opened.st_ino != observed.st_ino {
        return Err(FileProblem::failed("changed while being used"));
    }
    let mut entries = rustix::fs::Dir::read_from(&child).map_err(errno_to_problem)?;
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(errno_to_problem)?;
        let leaf = entry.file_name();
        if !matches!(leaf.to_bytes(), b"." | b"..") {
            remove_tree(child.as_fd(), leaf, depth + 1, steps)?;
        }
    }
    let current = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno_to_problem)?;
    if current.st_dev != opened.st_dev || current.st_ino != opened.st_ino {
        return Err(FileProblem::failed("changed while being used"));
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(errno_to_problem)
}

fn stat_fields(stat: &Stat) -> Result<(&'static str, i64, i64), FileProblem> {
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => "file",
        FileType::Directory => "folder",
        FileType::Symlink => "link",
        _ => "other",
    };
    let micros = i128::from(stat.st_mtime) * 1_000_000 + i128::from(stat.st_mtime_nsec) / 1000;
    let micros = i64::try_from(micros).map_err(|_| FileProblem::failed("mtime is outside Time"))?;
    if !(mo_def::limits::MO_TIME_MIN_US..=mo_def::limits::MO_TIME_MAX_US).contains(&micros) {
        return Err(FileProblem::failed("mtime is outside Time"));
    }
    Ok((kind, stat.st_size, micros))
}

fn temp_folder(root: BorrowedFd<'_>, prefix: &str) -> Result<String, FileProblem> {
    if !crate::files_common::valid_temp_prefix(prefix) {
        return Err(FileProblem::failed(
            "temporary folder needs a single name prefix",
        ));
    }
    for _ in 0..mo_def::limits::MO_LIMIT_TEMP_FOLDER_TRIES {
        let mut entropy = [0_u8; 16];
        getrandom::fill(&mut entropy)
            .map_err(|_| FileProblem::failed("temporary folder randomness"))?;
        let mut name = String::from(prefix);
        name.push('-');
        for byte in entropy {
            use std::fmt::Write as _;
            let _ = write!(name, "{byte:02x}");
        }
        match mkdirat(root, name.as_str(), Mode::from_raw_mode(0o700)) {
            Ok(()) => return Ok(name),
            Err(Errno::EXIST) => continue,
            Err(err) => return Err(errno_to_problem(err)),
        }
    }
    Err(FileProblem::failed(
        "temporary folder name collision limit exceeded",
    ))
}

fn real_temp_folder(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    folder: &Rc<RealFolder>,
    result_ty: u32,
    prefix: &Value,
) -> Result<Value, HostError> {
    let root = match resolve_folder_root(resolver, folder) {
        Ok(root) => root,
        Err(problem) => return make_file_error(heap, types, result_ty, prefix, problem),
    };
    let path = match temp_folder(root.as_fd(), prefix.as_text()) {
        Ok(path) => path,
        Err(problem) => return make_file_error(heap, types, result_ty, prefix, problem),
    };
    let result = heap
        .alloc_text(path.clone())
        .map_err(HostError::from)
        .and_then(|value| make_file_ok(heap, types, result_ty, value));
    if result.is_err() {
        let _ = unlinkat(&root, path.as_str(), AtFlags::REMOVEDIR);
    }
    result
}

pub(crate) struct WorkerOpenFile {
    pub(crate) fd: OwnedFd,
    pub(crate) path: String,
    pub(crate) read_only: bool,
}

pub(crate) struct OpenedRealFile {
    fd: Option<OwnedFd>,
    path: String,
    read_only: bool,
    open_files: Option<std::sync::Arc<crate::HandleCounter>>,
}

impl Drop for OpenedRealFile {
    fn drop(&mut self) {
        if let Some(open_files) = self.open_files.take() {
            open_files.release();
        }
    }
}

pub(crate) fn fork_open_file(value: &Value) -> Option<WorkerOpenFile> {
    let crate::OpenFileCap::Real(open_file) = value
        .as_capability()
        .inner
        .downcast_ref::<crate::OpenFileCap>()?
    else {
        return None;
    };
    let fd = fcntl_dupfd_cloexec(&open_file.fd, 0).ok()?;
    Some(WorkerOpenFile {
        fd,
        path: open_file.path.as_text().to_owned(),
        read_only: open_file.read_only,
    })
}

pub(crate) fn restore_worker_open_file(
    heap: &Heap,
    ty: u32,
    seed: &WorkerOpenFile,
) -> Result<Value, HostError> {
    let fd = fcntl_dupfd_cloexec(&seed.fd, 0).map_err(|_| HostError::Internal {
        reason: "could not duplicate worker file descriptor",
    })?;
    let path = heap.alloc_text(seed.path.clone())?;
    let open_files = std::sync::Arc::new(crate::HandleCounter::new(1));
    let handle = crate::OpenFileCap::Real(RealOpenFile {
        fd,
        path,
        read_only: seed.read_only,
        open_files,
    });
    Ok(heap.alloc_capability(Capability::File, ty, Rc::new(handle))?)
}

pub(crate) fn extract_opened_file(
    types: &TypeTable,
    result_ty: u32,
    val: &Value,
) -> Option<OpenedRealFile> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let Value::ChoiceRef { tag, payload } = val else {
        return None;
    };
    if *tag != ok_tag {
        return None;
    }
    let cap_val = Value::Ref(payload.clone());
    let crate::OpenFileCap::Real(open_file) = cap_val
        .as_capability()
        .inner
        .downcast_ref::<crate::OpenFileCap>()?
    else {
        return None;
    };
    let fd = fcntl_dupfd_cloexec(&open_file.fd, 0).ok()?;
    let open_files = std::sync::Arc::clone(&open_file.open_files);
    open_files
        .reserve(MO_LIMIT_OPEN_FILES + 1, "too many files open at once")
        .ok()?;
    Some(OpenedRealFile {
        fd: Some(fd),
        path: open_file.path.as_text().to_owned(),
        read_only: open_file.read_only,
        open_files: Some(open_files),
    })
}

pub(crate) fn wrap_opened_file(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    mut opened: OpenedRealFile,
) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let file_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let path = heap.alloc_text(std::mem::take(&mut opened.path))?;
    let fd = opened.fd.take().ok_or(HostError::Internal {
        reason: "could not transfer opened file descriptor",
    })?;
    let counter = opened.open_files.take().ok_or(HostError::Internal {
        reason: "could not transfer opened file handle reservation",
    })?;
    let handle = crate::OpenFileCap::Real(RealOpenFile {
        fd,
        path,
        read_only: opened.read_only,
        open_files: counter,
    });
    let cap_val = heap.alloc_capability(Capability::File, file_ty, Rc::new(handle))?;
    make_file_ok(heap, types, result_ty, cap_val)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mo-realfs-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(fs::create_dir_all(&dir).is_ok());
        dir
    }

    #[test]
    fn fallback_resolver_enforces_confinement_symlinks_modes_and_limits() {
        raise_nofile_limit_best_effort();
        let root = temp_root("fallback");
        let outside = temp_root("outside");
        fs::write(outside.join("secret.txt"), b"secret").expect("secret");
        fs::create_dir_all(root.join("a/b/c")).expect("nested");
        fs::write(root.join("a/b/c/file.txt"), b"hello").expect("file");
        symlink("c/file.txt", root.join("a/b/good_link")).expect("good_link");
        symlink("../b/c", root.join("a/b/good_dir_link")).expect("good_dir_link");
        symlink(outside.join("secret.txt"), root.join("abs_escape")).expect("abs_escape");
        symlink("../../../../etc/passwd", root.join("rel_escape")).expect("rel_escape");
        symlink("loop_b", root.join("loop_a")).expect("loop_a");
        symlink("loop_a", root.join("loop_b")).expect("loop_b");

        let root_fd = open_root_dir(&root).expect("open root");
        assert!(dir_fd_path(root_fd.as_fd(), true).is_some());

        for force_fallback in [true, false] {
            let mut st = ResolverState::new();
            st.force_fallback = force_fallback;

            let r = resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt", PathMode::Read)
                .expect("read file");
            assert_eq!(r.stat.st_size, 5);

            let r_link = resolve(&mut st, root_fd.as_fd(), "a/b/good_link", PathMode::Read)
                .expect("in-root symlink");
            assert_eq!(r_link.stat.st_size, 5);

            let r_dir = resolve(
                &mut st,
                root_fd.as_fd(),
                "a/b/good_dir_link",
                PathMode::Folder,
            )
            .expect("in-root dir symlink");
            assert_eq!(
                FileType::from_raw_mode(r_dir.stat.st_mode),
                FileType::Directory
            );

            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt", PathMode::Write).is_ok());
            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt", PathMode::Append).is_ok());
            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt", PathMode::Exists).is_ok());
            let _ = resolve(&mut st, root_fd.as_fd(), "a/b/c/new.txt", PathMode::Write)
                .expect("write new");
            let r_sp = resolve(
                &mut st,
                root_fd.as_fd(),
                "a/b/c/new.txt",
                PathMode::StrictParent,
            )
            .expect("strict parent");
            assert_eq!(r_sp.name, "new.txt");
            let _ = fs::remove_file(root.join("a/b/c/new.txt"));
            assert!(
                resolve(
                    &mut st,
                    root_fd.as_fd(),
                    "a/b/c/newdir",
                    PathMode::MakeFolder
                )
                .is_ok()
            );
            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt", PathMode::Remove).is_ok());
            assert!(resolve(&mut st, root_fd.as_fd(), "", PathMode::Folder).is_ok());

            assert!(resolve(&mut st, root_fd.as_fd(), "abs_escape", PathMode::Read).is_err());
            assert!(resolve(&mut st, root_fd.as_fd(), "rel_escape", PathMode::Read).is_err());
            assert!(
                resolve(
                    &mut st,
                    root_fd.as_fd(),
                    "../outside/secret.txt",
                    PathMode::Read
                )
                .is_err()
            );
            assert!(resolve(&mut st, root_fd.as_fd(), "/etc/passwd", PathMode::Read).is_err());
            assert!(resolve(&mut st, root_fd.as_fd(), "loop_a", PathMode::Read).is_err());
            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c", PathMode::Read).is_err());
            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt/", PathMode::Read).is_err());
            assert!(resolve(&mut st, root_fd.as_fd(), "a/b/c/file.txt", PathMode::Folder).is_err());
            assert!(
                resolve(
                    &mut st,
                    root_fd.as_fd(),
                    "missing/nested/file",
                    PathMode::Read
                )
                .is_err()
            );

            let long_path = "a".repeat(MO_LIMIT_HOST_PATH_SIZE as usize);
            assert!(resolve(&mut st, root_fd.as_fd(), &long_path, PathMode::Read).is_err());

            let deep = vec!["a"; MO_LIMIT_PATH_STEPS as usize + 5].join("/");
            assert!(resolve(&mut st, root_fd.as_fd(), &deep, PathMode::Exists).is_err());
        }

        let mut steps = 0u32;
        let st_a = statat(root_fd.as_fd(), "a", AtFlags::SYMLINK_NOFOLLOW).expect("stat a");
        let replayed = replay(
            root_fd.as_fd(),
            &[Ancestor {
                dev: st_a.st_dev as u64,
                ino: st_a.st_ino as u64,
                name: "a".to_string(),
            }],
            &mut steps,
        )
        .expect("replay valid ancestor");
        assert!(replayed.is_some());

        assert!(
            replay(
                root_fd.as_fd(),
                &[Ancestor {
                    dev: st_a.st_dev as u64,
                    ino: (st_a.st_ino as u64).wrapping_add(1),
                    name: "a".to_string(),
                }],
                &mut steps,
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn flock_fd_aborts_promptly_when_cancelled() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("mo-flock-cancel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("lockfile");
        fs::write(&path, b"x").expect("write");

        let holder = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open holder");
        flock_fd(holder.as_fd(), FlockOperation::LockExclusive, None).expect("acquire holder lock");

        let waiter = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open waiter");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            cancel_bg.store(true, Ordering::Release);
        });

        let start = Instant::now();
        let res = flock_fd(
            waiter.as_fd(),
            FlockOperation::LockExclusive,
            Some(cancel.as_ref()),
        );
        let elapsed = start.elapsed();
        let _ = trigger.join();

        assert!(res.is_err(), "expected flock_fd to abort on cancel");
        assert!(
            elapsed < Duration::from_secs(2),
            "flock_fd cancellation took too long: {elapsed:?}"
        );
        drop(holder);
        drop(waiter);
        let _ = fs::remove_dir_all(&dir);
    }
}
