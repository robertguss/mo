use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{MO_LIMIT_FILE_IO_BYTES, MO_LIMIT_OPEN_FILES, MO_LIMIT_VALUE_BYTES};
use mo_heap::{Heap, HeapBudget, ScratchGuard, Value};

use crate::HostError;
use crate::files_common::{
    EntryKind, FileProblem, find_case_tag, join_path, make_file_error, make_file_ok,
    make_names_or_entries, normalize_path, plain_relative,
};
use crate::files_common::{make_stat, valid_temp_prefix};

const META_ENTRY_OVERHEAD: usize = 48;

#[derive(Default)]
struct FakeFileLock {
    shared_holders: BTreeSet<u64>,
    exclusive_holder: Option<u64>,
}

pub(crate) struct FakeFsState {
    files: HashMap<String, Rc<Vec<u8>>>,
    folders: HashSet<String>,
    durable_files: HashMap<String, Rc<Vec<u8>>>,
    durable_folders: HashSet<String>,
    dirty_files: HashSet<String>,
    locks: HashMap<String, FakeFileLock>,
    next_handle_id: u64,
    next_temp_id: u64,
    allocations: Vec<(HeapBudget, usize)>,
}

fn entry_cost(live: Option<&Rc<Vec<u8>>>, durable: Option<&Rc<Vec<u8>>>, key_len: usize) -> usize {
    match (live, durable) {
        (None, None) => 0,
        (Some(a), None) | (None, Some(a)) => META_ENTRY_OVERHEAD + key_len + a.len(),
        (Some(a), Some(b)) if Rc::ptr_eq(a, b) => META_ENTRY_OVERHEAD + key_len + a.len(),
        (Some(a), Some(b)) => 2 * META_ENTRY_OVERHEAD + key_len + a.len() + b.len(),
    }
}

impl FakeFsState {
    fn new(_budget: HeapBudget) -> Self {
        Self {
            files: HashMap::new(),
            folders: HashSet::new(),
            durable_files: HashMap::new(),
            durable_folders: HashSet::new(),
            dirty_files: HashSet::new(),
            locks: HashMap::new(),
            next_handle_id: 1,
            next_temp_id: 1,
            allocations: Vec::new(),
        }
    }

    fn alloc_handle_id(&mut self) -> u64 {
        let id = self.next_handle_id;
        self.next_handle_id = self.next_handle_id.wrapping_add(1);
        id
    }

    fn lock_shared(&mut self, key: &str, handle_id: u64) -> Result<(), FileProblem> {
        if let Some(lock) = self.locks.get_mut(key) {
            match lock.exclusive_holder {
                Some(holder) if holder != handle_id => {
                    return Err(FileProblem::failed("file is locked exclusively"));
                }
                Some(_) => {
                    lock.exclusive_holder = None;
                    lock.shared_holders.insert(handle_id);
                    return Ok(());
                }
                None => {
                    lock.shared_holders.insert(handle_id);
                    return Ok(());
                }
            }
        }
        let mut lock = FakeFileLock::default();
        lock.shared_holders.insert(handle_id);
        self.locks.insert(key.to_string(), lock);
        Ok(())
    }

    fn lock_exclusive(&mut self, key: &str, handle_id: u64) -> Result<(), FileProblem> {
        if let Some(lock) = self.locks.get_mut(key) {
            if lock.exclusive_holder == Some(handle_id) {
                return Ok(());
            }
            if lock.exclusive_holder.is_some()
                || lock.shared_holders.iter().any(|&h| h != handle_id)
            {
                return Err(FileProblem::failed("file is locked"));
            }
            lock.shared_holders.remove(&handle_id);
            lock.exclusive_holder = Some(handle_id);
            return Ok(());
        }
        let lock = FakeFileLock {
            shared_holders: BTreeSet::new(),
            exclusive_holder: Some(handle_id),
        };
        self.locks.insert(key.to_string(), lock);
        Ok(())
    }

    fn release_lock(&mut self, key: &str, handle_id: u64) {
        if let Some(lock) = self.locks.get_mut(key) {
            lock.shared_holders.remove(&handle_id);
            if lock.exclusive_holder == Some(handle_id) {
                lock.exclusive_holder = None;
            }
            if lock.shared_holders.is_empty() && lock.exclusive_holder.is_none() {
                self.locks.remove(key);
            }
        }
    }

    fn charge_meta(&mut self, budget: &HeapBudget, bytes: usize) -> Result<(), HostError> {
        if bytes == 0 {
            return Ok(());
        }
        budget.charge(bytes)?;
        if let Some((_, amount)) = self
            .allocations
            .iter_mut()
            .find(|(b, _)| b.same_budget(budget))
        {
            *amount = amount.saturating_add(bytes);
        } else {
            self.allocations.push((budget.clone(), bytes));
        }
        Ok(())
    }

    fn release_meta(&mut self, preferred: &HeapBudget, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Some(pos) = self
            .allocations
            .iter()
            .position(|(b, _)| b.same_budget(preferred))
        {
            let take = bytes.min(self.allocations[pos].1);
            if take > 0 {
                self.allocations[pos].0.release(take);
                self.allocations[pos].1 -= take;
                bytes -= take;
            }
            if self.allocations[pos].1 == 0 {
                self.allocations.swap_remove(pos);
            }
        }
        while bytes > 0 {
            let Some((b, held)) = self.allocations.last_mut() else {
                break;
            };
            let take = bytes.min(*held);
            b.release(take);
            *held -= take;
            bytes -= take;
            if *held == 0 {
                self.allocations.pop();
            }
        }
    }

    fn adjust_meta(
        &mut self,
        budget: &HeapBudget,
        before: usize,
        after: usize,
    ) -> Result<(), HostError> {
        if after > before {
            self.charge_meta(budget, after - before)
        } else {
            self.release_meta(budget, before - after);
            Ok(())
        }
    }

    fn set_file(
        &mut self,
        budget: &HeapBudget,
        key: String,
        data: Rc<Vec<u8>>,
    ) -> Result<(), HostError> {
        let before = entry_cost(
            self.files.get(&key),
            self.durable_files.get(&key),
            key.len(),
        );
        let after = entry_cost(Some(&data), self.durable_files.get(&key), key.len());
        self.adjust_meta(budget, before, after)?;
        self.files.insert(key, data);
        Ok(())
    }

    fn remove_file(&mut self, budget: &HeapBudget, key: &str) -> bool {
        if self.files.contains_key(key) {
            let before = entry_cost(self.files.get(key), self.durable_files.get(key), key.len());
            let after = entry_cost(None, self.durable_files.get(key), key.len());
            self.files.remove(key);
            let _ = self.adjust_meta(budget, before, after);
            true
        } else {
            false
        }
    }

    fn rename_file(
        &mut self,
        budget: &HeapBudget,
        from_key: &str,
        to_key: String,
        data: Rc<Vec<u8>>,
    ) -> Result<(), HostError> {
        let before = entry_cost(
            self.files.get(from_key),
            self.durable_files.get(from_key),
            from_key.len(),
        ) + entry_cost(
            self.files.get(&to_key),
            self.durable_files.get(&to_key),
            to_key.len(),
        );
        let after = entry_cost(None, self.durable_files.get(from_key), from_key.len())
            + entry_cost(Some(&data), self.durable_files.get(&to_key), to_key.len());
        self.adjust_meta(budget, before, after)?;
        self.files.remove(from_key);
        self.files.insert(to_key, data);
        Ok(())
    }

    fn mark_dirty(&mut self, path: &str) {
        self.dirty_files.insert(path.to_string());
    }

    fn sync_file(&mut self, budget: &HeapBudget, path: &str) -> Result<(), HostError> {
        let live = self.files.get(path).cloned();
        let before = entry_cost(live.as_ref(), self.durable_files.get(path), path.len());
        let after = entry_cost(live.as_ref(), live.as_ref(), path.len());
        self.adjust_meta(budget, before, after)?;
        match live {
            Some(val) => {
                self.durable_files.insert(path.to_string(), val);
            }
            None => {
                self.durable_files.remove(path);
            }
        }
        let mut prefixes = Vec::new();
        collect_prefixes(path, false, &mut prefixes);
        for p in prefixes {
            self.durable_folders.insert(p);
        }
        self.dirty_files.remove(path);
        Ok(())
    }

    fn folder_exists(&self, path: &str) -> bool {
        path.is_empty() || self.folders.contains(path)
    }

    fn parent_folder_exists(&self, path: &str) -> bool {
        match path.rfind('/') {
            Some(slash) => self.folder_exists(&path[..slash]),
            None => true,
        }
    }

    fn blocked(&self, root_prefix: &str, full_path: &str) -> bool {
        for key in self.files.keys() {
            if (!root_prefix.is_empty() && key == root_prefix)
                || (key.len() < full_path.len()
                    && full_path.as_bytes()[key.len()] == b'/'
                    && full_path.starts_with(key.as_str()))
            {
                return true;
            }
        }
        false
    }
}

impl Drop for FakeFsState {
    fn drop(&mut self) {
        for (budget, amount) in self.allocations.drain(..) {
            if amount != 0 {
                budget.release(amount);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct FakeFolderCap {
    pub(crate) fs: Rc<RefCell<FakeFsState>>,
    pub(crate) prefix: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SharedFakeFolder {
    pub(crate) kind: Capability,
    pub(crate) folder: FakeFolderCap,
}

pub(crate) fn fork_fake_folder(cap: &Value) -> Option<SharedFakeFolder> {
    let cap_obj = cap.as_capability();
    let crate::FolderCap::Fake(folder) = cap_obj.inner.downcast_ref::<crate::FolderCap>()? else {
        return None;
    };
    Some(SharedFakeFolder {
        kind: cap_obj.kind,
        folder: folder.clone(),
    })
}

pub(crate) fn restore_fake_folder(
    heap: &Heap,
    ty: u32,
    shared: &SharedFakeFolder,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        shared.kind,
        ty,
        Rc::new(crate::FolderCap::Fake(shared.folder.clone())),
    )?)
}

pub(crate) struct FakeOpenFileCap {
    pub(crate) fs: Rc<RefCell<FakeFsState>>,
    pub(crate) key: String,
    pub(crate) path: Value,
    pub(crate) handle_id: u64,
    pub(crate) read_only: bool,
    pub(crate) open_files: std::sync::Arc<crate::HandleCounter>,
}

impl Drop for FakeOpenFileCap {
    fn drop(&mut self) {
        self.open_files.release();
        if let Ok(mut fs) = self.fs.try_borrow_mut() {
            fs.release_lock(&self.key, self.handle_id);
        }
    }
}

fn collect_prefixes(path: &str, include_self: bool, out: &mut Vec<String>) {
    let bytes = path.as_bytes();
    for i in 1..=bytes.len() {
        if (i == bytes.len() && !include_self) || (i < bytes.len() && bytes[i] != b'/') {
            continue;
        }
        out.push(path[..i].to_string());
    }
}

pub(crate) fn files_in_memory_with_folders(
    heap: &Heap,
    cap: Capability,
    result_ty: u32,
    files: &[(String, Vec<u8>)],
    folders: &[String],
) -> Result<Value, HostError> {
    if let Some(path) = files
        .iter()
        .map(|(path, _)| path)
        .chain(folders)
        .find(|path| path.as_bytes().contains(&0))
    {
        return Err(HostError::Bug {
            reason: "fake has a path that contains NUL",
            detail: Some(path.clone()),
        });
    }
    let mut state = FakeFsState::new(heap.budget().clone());
    for folder in folders {
        let mut prefixes = Vec::new();
        collect_prefixes(folder, true, &mut prefixes);
        for p in prefixes {
            if state.folders.insert(p.clone()) {
                state.charge_meta(heap.budget(), META_ENTRY_OVERHEAD + p.len())?;
            }
        }
    }
    for (path, bytes) in files {
        let mut prefixes = Vec::new();
        collect_prefixes(path, false, &mut prefixes);
        for p in prefixes {
            if state.folders.insert(p.clone()) {
                state.charge_meta(heap.budget(), META_ENTRY_OVERHEAD + p.len())?;
            }
        }
        let val = Rc::new(bytes.clone());
        state.set_file(heap.budget(), path.clone(), Rc::clone(&val))?;
        state.durable_files.insert(path.clone(), val);
    }
    state.durable_folders = state.folders.iter().cloned().collect();
    let folder = FakeFolderCap {
        fs: Rc::new(RefCell::new(state)),
        prefix: Some(String::new()),
    };
    Ok(heap.alloc_capability(cap, result_ty, Rc::new(crate::FolderCap::Fake(folder)))?)
}

pub(crate) fn files_in_memory(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    map_val: &Value,
    bytes_map: bool,
) -> Result<Value, HostError> {
    let map = map_val.as_map();

    for (k, _) in map.iter() {
        let key = k.as_text();
        if !plain_relative(key.as_bytes()) {
            return Err(HostError::Bug {
                reason: "fake has a key that is not a plain relative path",
                detail: Some(key.to_string()),
            });
        }
    }

    let mut folders = HashSet::new();
    let mut prefixes = Vec::new();
    for (k, _) in map.iter() {
        prefixes.clear();
        collect_prefixes(k.as_text(), false, &mut prefixes);
        for p in prefixes.drain(..) {
            folders.insert(p);
        }
    }
    for (k, _) in map.iter() {
        let key = k.as_text();
        if folders.contains(key) {
            return Err(HostError::Bug {
                reason: "fake has a file that is also a folder",
                detail: Some(key.to_string()),
            });
        }
    }

    let mut fs = FakeFsState::new(heap.budget().clone());
    for folder in folders {
        fs.charge_meta(heap.budget(), META_ENTRY_OVERHEAD + folder.len())?;
        fs.folders.insert(folder);
    }
    for (k, v) in map.iter() {
        let key = k.as_text().to_string();
        let raw_bytes = Rc::new(if bytes_map {
            v.as_bytes().to_vec()
        } else {
            v.as_text().as_bytes().to_vec()
        });
        fs.set_file(heap.budget(), key.clone(), Rc::clone(&raw_bytes))?;
        fs.durable_files.insert(key, raw_bytes);
    }
    fs.durable_folders = fs.folders.iter().cloned().collect();

    let cap = crate::FolderCap::Fake(FakeFolderCap {
        fs: Rc::new(RefCell::new(fs)),
        prefix: Some(String::new()),
    });
    let _ = types;
    Ok(heap.alloc_capability(Capability::Files, result_ty, Rc::new(cap))?)
}

pub(crate) fn call_fake_folder(
    heap: &Heap,
    types: &TypeTable,
    open_files: &std::sync::Arc<crate::HandleCounter>,
    folder: &FakeFolderCap,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    if op == HostOpId::FilesReadOnly {
        let derived = crate::FolderCap::Fake(FakeFolderCap {
            fs: Rc::clone(&folder.fs),
            prefix: folder.prefix.clone(),
        });
        return Ok(heap.alloc_capability(Capability::ReadFiles, result_ty, Rc::new(derived))?);
    }

    if op == HostOpId::FilesRename {
        return fake_rename(heap, types, folder, result_ty, args);
    }

    if op == HostOpId::FilesTempFolder {
        return fake_temp_folder(heap, types, folder, result_ty, &args[1]);
    }
    let raw_arg = args[1].as_text().as_bytes();
    let normalized = match (&folder.prefix, normalize_path(raw_arg)) {
        (Some(root_prefix), Ok(norm)) => {
            let joined = join_path(root_prefix, &norm);
            if (joined.len() as u64) > MO_LIMIT_VALUE_BYTES {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            Ok((root_prefix.as_str(), joined))
        }
        (None, _) => Err(FileProblem::not_allowed(false)),
        (Some(_), Err(p)) => Err(p),
    };

    if matches!(op, HostOpId::FilesWithin | HostOpId::ReadfilesWithin) {
        #[expect(
            clippy::expect_used,
            reason = "verified bytecode guarantees within returns a capability type"
        )]
        let cap_kind = types
            .get(result_ty)
            .capability
            .expect("within result is capability");
        let derived = crate::FolderCap::Fake(FakeFolderCap {
            fs: Rc::clone(&folder.fs),
            prefix: normalized.ok().map(|(_, full)| full),
        });
        return Ok(heap.alloc_capability(cap_kind, result_ty, Rc::new(derived))?);
    }

    let is_exists = matches!(op, HostOpId::FilesExists | HostOpId::ReadfilesExists);
    let (root_prefix, full_path) = match normalized {
        Ok(pair) => pair,
        Err(problem) => {
            if is_exists {
                return Ok(Value::Bool(false));
            }
            return make_file_error(heap, types, result_ty, &args[1], problem);
        }
    };

    let (block, root_folder, is_folder, existing_val) = {
        let fs = folder.fs.borrow();
        let block = fs.blocked(root_prefix, &full_path);
        let root_folder = fs.folder_exists(root_prefix);
        let is_folder = fs.folder_exists(&full_path);
        let existing_val = fs.files.get(&full_path).cloned();
        (block, root_folder, is_folder, existing_val)
    };
    let is_file = existing_val.is_some();

    if is_exists {
        return Ok(Value::Bool(!block && root_folder && (is_folder || is_file)));
    }

    let is_directory_op = matches!(
        op,
        HostOpId::FilesMakeFolder
            | HostOpId::FilesList
            | HostOpId::ReadfilesList
            | HostOpId::FilesEntries
            | HostOpId::ReadfilesEntries
    );
    if block || (is_directory_op && is_file) {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[1],
            FileProblem::failed("not a folder"),
        );
    }
    if !root_folder {
        return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
    }
    if matches!(op, HostOpId::FilesStatRaw | HostOpId::ReadfilesStatRaw) {
        if let Some(value) = existing_val {
            return make_stat(heap, types, result_ty, "file", value.len() as i64, 0);
        }
        return if is_folder {
            make_stat(heap, types, result_ty, "folder", 0, 0)
        } else {
            make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found())
        };
    }
    if matches!(op, HostOpId::FilesRemoveFolder | HostOpId::FilesRemoveAll) {
        return fake_remove_tree(
            heap,
            types,
            folder,
            result_ty,
            &args[1],
            root_prefix,
            &full_path,
            op,
        );
    }
    if !is_directory_op && is_folder {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[1],
            FileProblem::failed("is a folder"),
        );
    }
    if is_directory_op && op != HostOpId::FilesMakeFolder && !is_folder {
        return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
    }

    match op {
        HostOpId::FilesList
        | HostOpId::ReadfilesList
        | HostOpId::FilesEntries
        | HostOpId::ReadfilesEntries => fake_listing(heap, types, folder, &full_path, result_ty),
        HostOpId::FilesMakeFolder => {
            let mut to_add = Vec::new();
            {
                let fs = folder.fs.borrow();
                let mut candidates = Vec::new();
                collect_prefixes(&full_path, true, &mut candidates);
                for c in candidates {
                    if !fs.folders.contains(&c) {
                        to_add.push(c);
                    }
                }
            }
            let extra_meta: usize = to_add.iter().map(|p| META_ENTRY_OVERHEAD + p.len()).sum();
            let ok_val = make_file_ok(heap, types, result_ty, Value::Unit)?;
            {
                let mut fs = folder.fs.borrow_mut();
                if extra_meta != 0 {
                    fs.charge_meta(heap.budget(), extra_meta)?;
                }
                for p in to_add {
                    fs.folders.insert(p);
                }
            }
            Ok(ok_val)
        }
        HostOpId::FilesOpen => {
            let parent_ok = folder.fs.borrow().parent_folder_exists(&full_path);
            if !parent_ok {
                return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
            }
            if u64::from(open_files.get()) >= MO_LIMIT_OPEN_FILES {
                return Err(HostError::Bug {
                    reason: "too many files open at once",
                    detail: None,
                });
            }
            let create_empty = !is_file;
            let ok_tag = find_case_tag(types, result_ty, "Ok");
            let file_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
            let handle_id = folder.fs.borrow_mut().alloc_handle_id();
            let handle = crate::OpenFileCap::Fake(FakeOpenFileCap {
                fs: Rc::clone(&folder.fs),
                key: full_path.clone(),
                path: args[1].clone(),
                handle_id,
                read_only: false,
                open_files: std::sync::Arc::clone(open_files),
            });
            open_files.reserve(
                mo_def::limits::MO_LIMIT_OPEN_FILES,
                "too many files open at once",
            )?;
            let cap_val = heap.alloc_capability(Capability::File, file_ty, Rc::new(handle))?;
            let result = make_file_ok(heap, types, result_ty, cap_val)?;
            if create_empty {
                let mut fs = folder.fs.borrow_mut();
                if !fs.files.contains_key(&full_path) {
                    fs.set_file(heap.budget(), full_path.clone(), Rc::new(Vec::new()))?;
                    fs.mark_dirty(&full_path);
                }
            }
            Ok(result)
        }
        HostOpId::ReadfilesOpen => {
            if !is_file {
                return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
            }
            if u64::from(open_files.get()) >= MO_LIMIT_OPEN_FILES {
                return Err(HostError::Bug {
                    reason: "too many files open at once",
                    detail: None,
                });
            }
            let ok_tag = find_case_tag(types, result_ty, "Ok");
            let file_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
            let handle_id = folder.fs.borrow_mut().alloc_handle_id();
            let handle = crate::OpenFileCap::Fake(FakeOpenFileCap {
                fs: Rc::clone(&folder.fs),
                key: full_path,
                path: args[1].clone(),
                handle_id,
                read_only: true,
                open_files: std::sync::Arc::clone(open_files),
            });
            open_files.reserve(
                mo_def::limits::MO_LIMIT_OPEN_FILES,
                "too many files open at once",
            )?;
            let cap_val = heap.alloc_capability(Capability::File, file_ty, Rc::new(handle))?;
            make_file_ok(heap, types, result_ty, cap_val)
        }
        HostOpId::FilesWriteText | HostOpId::FilesAppendText | HostOpId::FilesWriteBytes => {
            let parent_ok = folder.fs.borrow().parent_folder_exists(&full_path);
            if !parent_ok {
                return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
            }
            let stored = match op {
                HostOpId::FilesWriteBytes => Rc::new(args[2].as_bytes().to_vec()),
                HostOpId::FilesWriteText => Rc::new(args[2].as_text().as_bytes().to_vec()),
                HostOpId::FilesAppendText => {
                    let prev = existing_val.as_deref().map_or(&[][..], Vec::as_slice);
                    let add = args[2].as_text().as_bytes();
                    let total =
                        prev.len()
                            .checked_add(add.len())
                            .ok_or(HostError::OutOfMemory {
                                value_bytes_limit: false,
                            })?;
                    if (total as u64) > MO_LIMIT_VALUE_BYTES {
                        return Err(HostError::OutOfMemory {
                            value_bytes_limit: false,
                        });
                    }
                    let mut scratch = ScratchGuard::new(heap.budget());
                    scratch.charge(total)?;
                    let mut combined = Vec::with_capacity(total);
                    combined.extend_from_slice(prev);
                    combined.extend_from_slice(add);
                    drop(scratch);
                    Rc::new(combined)
                }
                _ => unreachable!(),
            };
            let ok_val = make_file_ok(heap, types, result_ty, Value::Unit)?;
            {
                let mut fs = folder.fs.borrow_mut();
                fs.set_file(heap.budget(), full_path.clone(), stored)?;
                fs.mark_dirty(&full_path);
            }
            Ok(ok_val)
        }
        HostOpId::FilesRemove => {
            if !is_file {
                return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
            }
            let ok_val = make_file_ok(heap, types, result_ty, Value::Unit)?;
            {
                let mut fs = folder.fs.borrow_mut();
                if fs.remove_file(heap.budget(), &full_path) {
                    fs.mark_dirty(&full_path);
                }
            }
            Ok(ok_val)
        }
        HostOpId::FilesReadBytes | HostOpId::ReadfilesReadBytes => match existing_val {
            Some(val) => {
                let bytes_val = heap.alloc_bytes(val.as_ref().clone())?;
                make_file_ok(heap, types, result_ty, bytes_val)
            }
            None => make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found()),
        },
        HostOpId::FilesReadText | HostOpId::ReadfilesReadText => match existing_val {
            None => make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found()),
            Some(val) => match std::str::from_utf8(val.as_slice()) {
                Ok(s) => {
                    let text_val = heap.alloc_text(s.to_string())?;
                    make_file_ok(heap, types, result_ty, text_val)
                }
                Err(_) => {
                    make_file_error(heap, types, result_ty, &args[1], FileProblem::not_text())
                }
            },
        },
        _ => unreachable!("unexpected fake folder op {op:?}"),
    }
}

fn fake_listing(
    heap: &Heap,
    types: &TypeTable,
    folder: &FakeFolderCap,
    path: &str,
    result_ty: u32,
) -> Result<Value, HostError> {
    let mut unique = HashSet::<String>::new();
    let items: Vec<(String, EntryKind)> = {
        let fs = folder.fs.borrow();
        let n = path.len();
        let collect = |key: &str, set: &mut HashSet<String>| {
            if key.len() <= n {
                return;
            }
            if n != 0 && (!key.starts_with(path) || key.as_bytes()[n] != b'/') {
                return;
            }
            let start = if n == 0 { 0 } else { n + 1 };
            let rest = &key[start..];
            let end = rest.find('/').unwrap_or(rest.len());
            set.insert(rest[..end].to_string());
        };
        for k in fs.files.keys() {
            collect(k, &mut unique);
        }
        for k in &fs.folders {
            collect(k, &mut unique);
        }
        unique
            .into_iter()
            .map(|name| {
                let full = join_path(path, &name);
                let kind = if fs.folders.contains(&full) {
                    EntryKind::Folder
                } else {
                    EntryKind::File
                };
                (name, kind)
            })
            .collect()
    };
    make_names_or_entries(heap, types, result_ty, items)
}

fn fake_rename(
    heap: &Heap,
    types: &TypeTable,
    folder: &FakeFolderCap,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let from_norm = match normalize_path(args[1].as_text().as_bytes()) {
        Ok(p) => p,
        Err(problem) => return make_file_error(heap, types, result_ty, &args[1], problem),
    };
    let to_norm = match normalize_path(args[2].as_text().as_bytes()) {
        Ok(p) => p,
        Err(problem) => return make_file_error(heap, types, result_ty, &args[2], problem),
    };
    let Some(root_prefix) = folder.prefix.as_deref() else {
        return make_file_error(
            heap,
            types,
            result_ty,
            &args[1],
            FileProblem::not_allowed(false),
        );
    };
    let from_path = join_path(root_prefix, &from_norm);
    let to_path = join_path(root_prefix, &to_norm);
    if (from_path.len() as u64) > MO_LIMIT_VALUE_BYTES
        || (to_path.len() as u64) > MO_LIMIT_VALUE_BYTES
    {
        return Err(HostError::OutOfMemory {
            value_bytes_limit: false,
        });
    }

    let kept_val = {
        let fs = folder.fs.borrow();
        if fs.blocked(root_prefix, &from_path) {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                FileProblem::failed("not a folder"),
            );
        }
        if !fs.folder_exists(root_prefix) {
            return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
        }
        if fs.folder_exists(&from_path) {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                FileProblem::failed("is a folder"),
            );
        }
        let Some(val) = fs.files.get(&from_path).cloned() else {
            return make_file_error(heap, types, result_ty, &args[1], FileProblem::not_found());
        };
        if fs.blocked(root_prefix, &to_path) {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[2],
                FileProblem::failed("not a folder"),
            );
        }
        if fs.folder_exists(&to_path) {
            return make_file_error(
                heap,
                types,
                result_ty,
                &args[2],
                FileProblem::failed("is a folder"),
            );
        }
        if !fs.parent_folder_exists(&to_path) {
            return make_file_error(heap, types, result_ty, &args[2], FileProblem::not_found());
        }
        val
    };

    if from_path == to_path {
        return make_file_ok(heap, types, result_ty, Value::Unit);
    }

    let ok_val = make_file_ok(heap, types, result_ty, Value::Unit)?;
    {
        let mut fs = folder.fs.borrow_mut();
        fs.rename_file(heap.budget(), &from_path, to_path.clone(), kept_val)?;
        fs.mark_dirty(&from_path);
        fs.mark_dirty(&to_path);
    }
    Ok(ok_val)
}

pub(crate) fn call_fake_file(
    heap: &Heap,
    types: &TypeTable,
    file: &FakeOpenFileCap,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    match op {
        HostOpId::FilesLockShared => {
            let res = file.fs.borrow_mut().lock_shared(&file.key, file.handle_id);
            match res {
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
            let res = file
                .fs
                .borrow_mut()
                .lock_exclusive(&file.key, file.handle_id);
            match res {
                Ok(()) => make_file_ok(heap, types, result_ty, Value::Unit),
                Err(p) => make_file_error(heap, types, result_ty, &file.path, p),
            }
        }
        HostOpId::FilesUnlock => {
            file.fs.borrow_mut().release_lock(&file.key, file.handle_id);
            make_file_ok(heap, types, result_ty, Value::Unit)
        }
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
            file.fs.borrow_mut().sync_file(heap.budget(), &file.key)?;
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
            let current = file.fs.borrow().files.get(&file.key).cloned();
            let Some(val) = current else {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_found(),
                );
            };
            let bytes = val.as_slice();
            let slice = if count > 0 && (offset as u64) < (bytes.len() as u64) {
                let start = offset as usize;
                let avail = bytes.len() - start;
                let take = (count as usize).min(avail);
                bytes[start..start + take].to_vec()
            } else {
                Vec::new()
            };
            let out = heap.alloc_bytes(slice)?;
            make_file_ok(heap, types, result_ty, out)
        }
        HostOpId::FilesSize => {
            let len = file.fs.borrow().files.get(&file.key).map(|v| v.len());
            let Some(len) = len else {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_found(),
                );
            };
            make_file_ok(heap, types, result_ty, Value::Int(len as i64))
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
            let current = file.fs.borrow().files.get(&file.key).cloned();
            let Some(val) = current else {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_found(),
                );
            };
            let src = args[2].as_bytes();
            if src.is_empty() {
                return make_file_ok(heap, types, result_ty, Value::Unit);
            }
            let off_u64 = offset as u64;
            if off_u64 > MO_LIMIT_VALUE_BYTES || (src.len() as u64) > MO_LIMIT_VALUE_BYTES - off_u64
            {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            let off = offset as usize;
            let cur = val.as_slice();
            let new_len = (off + src.len()).max(cur.len());
            let mut scratch = ScratchGuard::new(heap.budget());
            scratch.charge(new_len)?;
            let mut buf = vec![0u8; new_len];
            buf[..cur.len()].copy_from_slice(cur);
            buf[off..off + src.len()].copy_from_slice(src);
            drop(scratch);
            let updated = Rc::new(buf);
            let ok_val = make_file_ok(heap, types, result_ty, Value::Unit)?;
            {
                let mut fs = file.fs.borrow_mut();
                fs.set_file(heap.budget(), file.key.clone(), updated)?;
                fs.mark_dirty(&file.key);
            }
            Ok(ok_val)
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
            let current = file.fs.borrow().files.get(&file.key).cloned();
            let Some(val) = current else {
                return make_file_error(
                    heap,
                    types,
                    result_ty,
                    &file.path,
                    FileProblem::not_found(),
                );
            };
            if (size as u64) > MO_LIMIT_VALUE_BYTES {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            let target = size as usize;
            let cur = val.as_slice();
            let updated = if target <= cur.len() {
                Rc::new(cur[..target].to_vec())
            } else {
                let mut scratch = ScratchGuard::new(heap.budget());
                scratch.charge(target)?;
                let mut buf = vec![0u8; target];
                buf[..cur.len()].copy_from_slice(cur);
                drop(scratch);
                Rc::new(buf)
            };
            let ok_val = make_file_ok(heap, types, result_ty, Value::Unit)?;
            {
                let mut fs = file.fs.borrow_mut();
                fs.set_file(heap.budget(), file.key.clone(), updated)?;
                fs.mark_dirty(&file.key);
            }
            Ok(ok_val)
        }
        _ => unreachable!("unexpected fake file op {op:?}"),
    }
}

const CRASH_SECTOR: usize = 512;

fn sector_slice(bytes: &[u8], sector: usize, max_len: usize) -> &[u8] {
    let start = sector * CRASH_SECTOR;
    if start >= bytes.len() || start >= max_len {
        return &[];
    }
    let end = ((sector + 1) * CRASH_SECTOR).min(max_len).min(bytes.len());
    &bytes[start..end]
}

pub(crate) fn files_crash(
    heap: &Heap,
    result_ty: u32,
    folder: &FakeFolderCap,
    seed: i64,
) -> Result<Value, HostError> {
    let (live_files, durable_files, durable_folders, dirty) = {
        let fs = folder.fs.borrow();
        (
            fs.files.clone(),
            fs.durable_files.clone(),
            fs.durable_folders.clone(),
            fs.dirty_files.clone(),
        )
    };
    let mut rng = crate::chaos::SplitMix64::new(seed as u64);

    let mut candidates: BTreeSet<String> = dirty.into_iter().collect();
    for key in live_files.keys() {
        candidates.insert(key.clone());
    }
    for key in durable_files.keys() {
        candidates.insert(key.clone());
    }

    let mut out_files: HashMap<String, Vec<u8>> = HashMap::new();
    for (key, val) in &durable_files {
        out_files.insert(key.clone(), val.as_ref().clone());
    }

    for path in &candidates {
        let live = live_files.get(path);
        let durable = durable_files.get(path);
        let live_bytes: &[u8] = live.map_or(&[], |v| v.as_slice());
        let durable_bytes: &[u8] = durable.map_or(&[], |v| v.as_slice());
        if live_bytes == durable_bytes {
            continue;
        }
        match (live, durable) {
            (None, Some(_)) => {
                if rng.next_u64() % 2 == 1 {
                    out_files.remove(path);
                }
            }
            (Some(_), _) => {
                let max_len = live_bytes.len().max(durable_bytes.len());
                let sectors = max_len.div_ceil(CRASH_SECTOR);
                let mut result: Vec<u8> = Vec::new();
                let mut any_kept = durable.is_some();
                for s in 0..sectors {
                    let live_seg = sector_slice(live_bytes, s, max_len);
                    let dur_seg = sector_slice(durable_bytes, s, max_len);
                    if live_seg == dur_seg {
                        result.extend_from_slice(live_seg);
                        continue;
                    }
                    match rng.next_u64() % 3 {
                        0 => {
                            result.extend_from_slice(dur_seg);
                        }
                        1 => {
                            any_kept = true;
                            result.extend_from_slice(live_seg);
                        }
                        _ => {
                            any_kept = true;
                            if live_seg.is_empty() {
                                continue;
                            }
                            let tear = if live_seg.len() == 1 {
                                1
                            } else {
                                1 + (rng.next_u64() % (live_seg.len() as u64 - 1)) as usize
                            };
                            result.extend_from_slice(&live_seg[..tear]);
                            for i in tear..live_seg.len() {
                                result.push(dur_seg.get(i).copied().unwrap_or(0));
                            }
                        }
                    }
                }
                if any_kept {
                    out_files.insert(path.clone(), result);
                } else {
                    out_files.remove(path);
                }
            }
            (None, None) => {}
        }
    }

    let mut state = FakeFsState::new(heap.budget().clone());
    let mut folder_keys: BTreeSet<String> = durable_folders.into_iter().collect();
    for key in out_files.keys() {
        let mut prefixes = Vec::new();
        collect_prefixes(key, false, &mut prefixes);
        for p in prefixes {
            folder_keys.insert(p);
        }
    }
    for f in &folder_keys {
        if state.folders.insert(f.clone()) {
            state.charge_meta(heap.budget(), META_ENTRY_OVERHEAD + f.len())?;
        }
    }
    state.durable_folders = state.folders.iter().cloned().collect();
    for (key, bytes) in out_files {
        let val = Rc::new(bytes);
        state.set_file(heap.budget(), key.clone(), Rc::clone(&val))?;
        state.durable_files.insert(key, val);
    }
    let cap = crate::FolderCap::Fake(FakeFolderCap {
        fs: Rc::new(RefCell::new(state)),
        prefix: folder.prefix.clone(),
    });
    Ok(heap.alloc_capability(Capability::Files, result_ty, Rc::new(cap))?)
}

#[expect(
    clippy::too_many_arguments,
    reason = "fake folder removal returns the shared FileError layout"
)]
fn fake_remove_tree(
    heap: &Heap,
    types: &TypeTable,
    folder: &FakeFolderCap,
    result_ty: u32,
    path_value: &Value,
    root: &str,
    path: &str,
    op: HostOpId,
) -> Result<Value, HostError> {
    if path == root {
        return make_file_error(
            heap,
            types,
            result_ty,
            path_value,
            FileProblem::not_allowed(false),
        );
    }
    let mut fs = folder.fs.borrow_mut();
    let prefix = format!("{path}/");
    let paths = |item: &&String| item.as_str() == path || item.starts_with(&prefix);
    let files: Vec<_> = fs.files.keys().filter(paths).cloned().collect();
    let directories: Vec<_> = fs.folders.iter().filter(paths).cloned().collect();
    if files.is_empty() && directories.is_empty() {
        return make_file_error(heap, types, result_ty, path_value, FileProblem::not_found());
    }
    if op == HostOpId::FilesRemoveFolder && (directories.len() != 1 || !files.is_empty()) {
        return make_file_error(
            heap,
            types,
            result_ty,
            path_value,
            FileProblem::failed("expected an empty folder"),
        );
    }
    let result = make_file_ok(heap, types, result_ty, Value::Unit)?;
    for file in files {
        fs.remove_file(heap.budget(), &file);
        fs.mark_dirty(&file);
    }
    for dir in directories {
        fs.folders.remove(&dir);
        fs.release_meta(heap.budget(), META_ENTRY_OVERHEAD + dir.len());
    }
    Ok(result)
}

fn fake_temp_folder(
    heap: &Heap,
    types: &TypeTable,
    folder: &FakeFolderCap,
    result_ty: u32,
    prefix: &Value,
) -> Result<Value, HostError> {
    let Some(root) = &folder.prefix else {
        return make_file_error(
            heap,
            types,
            result_ty,
            prefix,
            FileProblem::not_allowed(false),
        );
    };
    if !valid_temp_prefix(prefix.as_text()) {
        return make_file_error(
            heap,
            types,
            result_ty,
            prefix,
            FileProblem::failed("temporary folder needs a single name prefix"),
        );
    }
    let mut fs = folder.fs.borrow_mut();
    if !fs.folder_exists(root) {
        return make_file_error(heap, types, result_ty, prefix, FileProblem::not_found());
    }
    for _ in 0..mo_def::limits::MO_LIMIT_TEMP_FOLDER_TRIES {
        let name = format!("{}-{:032x}", prefix.as_text(), fs.next_temp_id);
        fs.next_temp_id = fs.next_temp_id.wrapping_add(1);
        let path = join_path(root, &name);
        if fs.files.contains_key(&path) || fs.folders.contains(&path) {
            continue;
        }
        let payload = heap.alloc_text(name)?;
        let result = make_file_ok(heap, types, result_ty, payload)?;
        fs.charge_meta(heap.budget(), META_ENTRY_OVERHEAD + path.len())?;
        fs.folders.insert(path);
        return Ok(result);
    }
    make_file_error(
        heap,
        types,
        result_ty,
        prefix,
        FileProblem::failed("temporary folder name collision limit exceeded"),
    )
}
