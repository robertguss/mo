use std::cell::RefCell;
use std::collections::VecDeque;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{Capability, TypeKind};
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_HOST_PATH_SIZE, MO_LIMIT_OPEN_DATABASES, MO_LIMIT_OPEN_FOLDERS, MO_LIMIT_SQL_BYTES,
    MO_LIMIT_SQL_COMPOUND_SELECT, MO_LIMIT_SQL_EXPR_DEPTH, MO_LIMIT_SQL_LIKE_PATTERN_BYTES,
    MO_LIMIT_SQL_MAX_PAGES, MO_LIMIT_SQL_PARAMETERS, MO_LIMIT_SQL_PROGRESS_STEPS,
    MO_LIMIT_SQL_STATS_STATEMENTS, MO_LIMIT_SQL_TRIGGER_DEPTH, MO_LIMIT_SQL_VALUE_BYTES,
};
use mo_heap::{Heap, Value};
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::{Value as SqlParam, ValueRef};
use rusqlite::{Connection, ErrorCode, OpenFlags};
#[cfg(unix)]
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, openat, statat, unlinkat};
#[cfg(unix)]
use rustix::io::{Errno, fcntl_dupfd_cloexec};

use crate::HostError;
use crate::files_common::{
    FileProblem, FileStatus, find_case_tag, is_reserved_service_store_path, normalize_path,
    plain_relative,
};
#[cfg(unix)]
use crate::real_files::{PathMode, ProtectedStoreIds, ResolverState, dir_fd_path, resolve_checked};

static SQLITE_OPEN_MUTEX: Mutex<()> = Mutex::new(());

#[cfg(unix)]
struct RealSqliteRoot {
    fd: OwnedFd,
    open_folders: std::sync::Arc<crate::HandleCounter>,
    protect_service_stores: bool,
}

#[cfg(unix)]
impl Drop for RealSqliteRoot {
    fn drop(&mut self) {
        self.open_folders.release();
    }
}

#[derive(Default)]
struct FakeQueryStats {
    query_count: i64,
    exec_count: i64,
    statements: VecDeque<String>,
}

struct FakeSqliteEntry {
    path: String,
    conn: Option<Rc<RefCell<Connection>>>,
    raw: Option<Vec<u8>>,
    stats: Rc<RefCell<FakeQueryStats>>,
}

pub(crate) struct FakeSqliteHub {
    entries: Vec<FakeSqliteEntry>,
}

pub(crate) struct SharedFakeSqlite(Rc<RefCell<FakeSqliteHub>>);

enum SqliteCap {
    #[cfg(unix)]
    Real(RealSqliteRoot),
    Fake(Rc<RefCell<FakeSqliteHub>>),
}

#[cfg(unix)]
fn stat_id_to_u64<T: TryInto<u64>>(val: T) -> u64 {
    val.try_into().unwrap_or(0)
}

#[cfg(unix)]
#[derive(Clone, PartialEq, Eq)]
struct SqlitePoolKey {
    dev: u64,
    ino: u64,
    full_path: String,
}

#[cfg(unix)]
#[derive(Default)]
struct SqlitePoolInner {
    entries: Vec<(SqlitePoolKey, Connection)>,
}

#[cfg(unix)]
impl SqlitePoolInner {
    fn take(&mut self, key: &SqlitePoolKey) -> Option<Connection> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.swap_remove(pos).1)
    }

    fn put(&mut self, key: SqlitePoolKey, conn: Connection) {
        if let Some((_, slot)) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            let evicted = std::mem::replace(slot, conn);
            let _guard = SQLITE_OPEN_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(evicted);
            return;
        }
        if self.entries.len() >= MO_LIMIT_OPEN_DATABASES as usize {
            let (_, evicted) = self.entries.remove(0);
            let _guard = SQLITE_OPEN_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(evicted);
        }
        self.entries.push((key, conn));
    }
}

#[cfg(unix)]
impl Drop for SqlitePoolInner {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            let _guard = SQLITE_OPEN_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.entries.clear();
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Default)]
pub struct SqlitePool(Rc<RefCell<SqlitePoolInner>>);

#[cfg(unix)]
impl SqlitePool {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        let mut inner = self.0.borrow_mut();
        if !inner.entries.is_empty() {
            let _guard = SQLITE_OPEN_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.entries.clear();
        }
    }
}

enum DbHandle {
    Owned {
        conn: RefCell<Option<Connection>>,
        serialize_close: bool,
    },
    #[cfg(unix)]
    Pooled {
        conn: RefCell<Option<Connection>>,
        key: SqlitePoolKey,
        pool: Rc<RefCell<SqlitePoolInner>>,
    },
    Shared {
        conn: Rc<RefCell<Connection>>,
        stats: Rc<RefCell<FakeQueryStats>>,
    },
}

pub(crate) fn sqlite_is_fake_val(v: &mo_heap::Value) -> bool {
    matches!(
        v.as_capability().inner.downcast_ref::<SqliteCap>(),
        Some(SqliteCap::Fake(_))
    )
}

pub(crate) fn chaos_sqlite_fake(args: &[mo_heap::Value], op: HostOpId) -> bool {
    match op {
        HostOpId::SqliteRun
        | HostOpId::SqliteQuery
        | HostOpId::SqliteExecute
        | HostOpId::SqliteExecBatch => matches!(
            args[0].as_capability().inner.downcast_ref::<DatabaseCap>(),
            Some(db) if db.is_fake()
        ),
        _ => false,
    }
}

pub(crate) fn chaos_sqlite_error(
    heap: &mo_heap::Heap,
    types: &TypeTable,
    result_ty: u32,
) -> Result<mo_heap::Value, HostError> {
    error_failed(heap, types, result_ty, "chaos injected busy")
}

pub(crate) struct DatabaseCap {
    handle: DbHandle,
    open_databases: std::sync::Arc<crate::HandleCounter>,
}

impl DatabaseCap {
    fn is_fake(&self) -> bool {
        matches!(self.handle, DbHandle::Shared { .. })
    }
}

impl Drop for DatabaseCap {
    fn drop(&mut self) {
        match &mut self.handle {
            DbHandle::Owned {
                conn,
                serialize_close: true,
            } => {
                let _guard = SQLITE_OPEN_MUTEX
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(conn.get_mut().take());
            }
            #[cfg(unix)]
            DbHandle::Pooled { conn, key, pool } => {
                if let Some(conn) = conn.get_mut().take() {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK;");
                    }
                    if conn.is_autocommit()
                        && conn.execute_batch("PRAGMA foreign_keys = ON;").is_ok()
                    {
                        pool.borrow_mut().put(key.clone(), conn);
                    } else {
                        let _guard = SQLITE_OPEN_MUTEX
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        drop(conn);
                    }
                }
            }
            _ => {}
        }
        self.open_databases.release();
    }
}

impl DatabaseCap {
    fn with_conn<R>(&self, f: impl FnOnce(&mut Connection) -> R) -> R {
        match &self.handle {
            DbHandle::Owned { conn, .. } => {
                let mut borrow = conn.borrow_mut();
                #[expect(
                    clippy::expect_used,
                    reason = "owned SQLite connection option is only absent after drop or loan"
                )]
                let c = borrow.as_mut().expect("database handle alive");
                f(c)
            }
            #[cfg(unix)]
            DbHandle::Pooled { conn, .. } => {
                let mut borrow = conn.borrow_mut();
                #[expect(
                    clippy::expect_used,
                    reason = "pooled SQLite connection option is only absent after drop or loan"
                )]
                let c = borrow.as_mut().expect("pooled database handle alive");
                f(c)
            }
            DbHandle::Shared { conn, .. } => {
                let mut borrow = conn.borrow_mut();
                f(&mut borrow)
            }
        }
    }
}

fn find_record_field(types: &TypeTable, record_ty: u32, name: &str) -> usize {
    let t = types.get(record_ty);
    debug_assert_eq!(t.kind, TypeKind::Record);
    for (i, f) in t.fields.iter().enumerate() {
        if f.name.as_deref() == Some(name) {
            return i;
        }
    }
    unreachable!("missing field {name} on record type {record_ty}");
}

fn find_sqlite_value_type(types: &TypeTable) -> u32 {
    for (i, t) in types.items.iter().enumerate() {
        if t.kind == TypeKind::Choice && t.name.as_deref() == Some("Sqlite.Value") {
            return i as u32;
        }
    }
    unreachable!("Sqlite.Value type must exist when Sqlite params are bound");
}

fn make_sqlite_ok(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    value: Value,
) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    Ok(heap.make_case(types, result_ty, ok_tag, vec![value])?)
}

fn error_outside_folder(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    path_val: &Value,
) -> Result<Value, HostError> {
    let err_tag = find_case_tag(types, result_ty, "Error");
    let err_ty = types.get(result_ty).cases[err_tag as usize].fields[0].ty;
    let tag = find_case_tag(types, err_ty, "OutsideFolder");
    let err_val = heap.make_case(types, err_ty, tag, vec![path_val.clone()])?;
    Ok(heap.make_case(types, result_ty, err_tag, vec![err_val])?)
}

fn error_text_msg(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    case_name: &str,
    msg: &str,
    fallback: &str,
) -> Result<Value, HostError> {
    let chosen = if msg.is_empty() { fallback } else { msg };
    let err_tag = find_case_tag(types, result_ty, "Error");
    let err_ty = types.get(result_ty).cases[err_tag as usize].fields[0].ty;
    let tag = find_case_tag(types, err_ty, case_name);
    let text_val = heap.alloc_text(chosen.to_string())?;
    let err_val = heap.make_case(types, err_ty, tag, vec![text_val])?;
    Ok(heap.make_case(types, result_ty, err_tag, vec![err_val])?)
}

fn error_not_permitted(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    reason: Option<&str>,
) -> Result<Value, HostError> {
    error_text_msg(
        heap,
        types,
        result_ty,
        "NotPermitted",
        reason.unwrap_or(""),
        "statement is not permitted",
    )
}

fn error_failed(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    reason: &str,
) -> Result<Value, HostError> {
    error_text_msg(heap, types, result_ty, "SqlFailed", reason, "sqlite error")
}

fn file_error_to_sqlite(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    path_val: &Value,
    err: FileProblem,
) -> Result<Value, HostError> {
    match err.status {
        FileStatus::NotAllowed => error_outside_folder(heap, types, result_ty, path_val),
        FileStatus::NotFound => error_failed(heap, types, result_ty, "no such file or folder"),
        FileStatus::Failed(reason) => error_failed(heap, types, result_ty, &reason),
        FileStatus::NotText => error_failed(heap, types, result_ty, "invalid text"),
    }
}

fn is_sqlite_nomem(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _) if e.code == ErrorCode::OutOfMemory
    )
}

fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(e.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn is_sqlite_auth(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _) if e.code == ErrorCode::AuthorizationForStatementDenied
    )
}

fn sqlite_err_message(err: &rusqlite::Error) -> String {
    match err {
        rusqlite::Error::SqliteFailure(code, _) if code.code == ErrorCode::OperationInterrupted => {
            "SQL query step limit exceeded".to_string()
        }
        rusqlite::Error::SqliteFailure(_, Some(msg)) => msg.clone(),
        other => other.to_string(),
    }
}

fn configure_connection(conn: &Connection) -> Result<(), rusqlite::Error> {
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false);
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_SQL_LENGTH,
        i32::try_from(MO_LIMIT_SQL_BYTES).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_VARIABLE_NUMBER,
        i32::try_from(MO_LIMIT_SQL_PARAMETERS).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_LENGTH,
        i32::try_from(MO_LIMIT_SQL_VALUE_BYTES).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_EXPR_DEPTH,
        i32::try_from(MO_LIMIT_SQL_EXPR_DEPTH).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_COMPOUND_SELECT,
        i32::try_from(MO_LIMIT_SQL_COMPOUND_SELECT).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH,
        i32::try_from(MO_LIMIT_SQL_LIKE_PATTERN_BYTES).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(
        Limit::SQLITE_LIMIT_TRIGGER_DEPTH,
        i32::try_from(MO_LIMIT_SQL_TRIGGER_DEPTH).unwrap_or(i32::MAX),
    );
    let _ = conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 1);
    let _ = conn.execute_batch(&format!(
        "PRAGMA max_page_count = {MO_LIMIT_SQL_MAX_PAGES};"
    ));
    conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA foreign_keys = ON;")
}

fn check_db_header(
    conn: &Connection,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    configure_connection(conn).map_err(|e| sqlite_err_message(&e))?;
    for _ in 0..100 {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err("SQL operation cancelled".to_string());
        }
        match conn.execute_batch("SELECT count(*) FROM sqlite_schema;") {
            Ok(()) => return Ok(()),
            Err(ref e) if is_sqlite_busy(e) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(sqlite_err_message(&e)),
        }
    }
    Err("database is locked".to_string())
}

#[cfg(unix)]
fn ensure_wal_mode(
    conn: &Connection,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    for _ in 0..100 {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err("SQL operation cancelled".to_string());
        }
        let mode_res: Result<String, rusqlite::Error> =
            conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0));
        match mode_res {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => {}
            Err(ref e) if is_sqlite_busy(e) => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(e) => return Err(sqlite_err_message(&e)),
        }
        match conn.execute_batch("PRAGMA journal_mode = WAL;") {
            Ok(()) => return Ok(()),
            Err(ref e) if is_sqlite_busy(e) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(sqlite_err_message(&e)),
        }
    }
    Err("database is locked".to_string())
}

#[cfg(unix)]
fn init_real_wal_connection(
    conn: &Connection,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    check_db_header(conn, cancel)?;
    ensure_wal_mode(conn, cancel)?;
    for _ in 0..100 {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err("SQL operation cancelled".to_string());
        }
        match conn.execute_batch("SELECT count(*) FROM sqlite_schema;") {
            Ok(()) => return Ok(()),
            Err(ref e) if is_sqlite_busy(e) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(sqlite_err_message(&e)),
        }
    }
    Err("database is locked".to_string())
}

#[cfg(unix)]
fn unlink_new_db_files(dir_fd: BorrowedFd<'_>, leaf: &str) {
    const SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];
    for suffix in SUFFIXES {
        let candidate = format!("{leaf}{suffix}");
        let _ = unlinkat(dir_fd, candidate.as_str(), AtFlags::empty());
    }
}

#[cfg(unix)]
fn check_leaf_and_sidecars(dir_fd: BorrowedFd<'_>, leaf: &str) -> Result<(), (bool, &'static str)> {
    const SUFFIXES: [&str; 4] = ["", "-journal", "-wal", "-shm"];
    for (i, suffix) in SUFFIXES.iter().enumerate() {
        let candidate = format!("{leaf}{suffix}");
        if candidate.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
            return Err((false, "path too long"));
        }
        match statat(dir_fd, candidate.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let ft = FileType::from_raw_mode(st.st_mode);
                if ft == FileType::Symlink {
                    return Err((true, ""));
                }
                if i == 0 {
                    if ft == FileType::Directory {
                        return Err((false, "is a folder"));
                    }
                    if ft != FileType::RegularFile {
                        return Err((false, "not a regular file"));
                    }
                }
            }
            Err(Errno::NOENT) => {}
            Err(e) => {
                let outside = matches!(e, Errno::ACCESS | Errno::PERM | Errno::LOOP);
                let reason = if e == Errno::LOOP {
                    "too many links"
                } else {
                    "unable to access path"
                };
                return Err((outside, reason));
            }
        }
    }
    Ok(())
}

fn paths_overlap(a: &str, b: &str) -> bool {
    if a.len() == b.len() {
        return a == b;
    }
    if a.len() < b.len() {
        b.as_bytes()[a.len()] == b'/' && b.starts_with(a)
    } else {
        a.as_bytes()[b.len()] == b'/' && a.starts_with(b)
    }
}

fn skip_sql_ws_comments(bytes: &[u8]) -> &[u8] {
    let mut i = 0usize;
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b) {
            i += 1;
        } else if i + 1 < len && b == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                i = len;
            }
        } else {
            break;
        }
    }
    &bytes[i..]
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn sql_is_vacuum_into(sql: &str) -> bool {
    let mut rest = skip_sql_ws_comments(sql.as_bytes());
    if rest.is_empty() || !is_ident_start(rest[0]) {
        return false;
    }
    let end1 = rest
        .iter()
        .position(|&b| !is_ident_cont(b))
        .unwrap_or(rest.len());
    if !rest[..end1].eq_ignore_ascii_case(b"VACUUM") {
        return false;
    }
    rest = skip_sql_ws_comments(&rest[end1..]);
    if rest.is_empty() || !is_ident_start(rest[0]) {
        return false;
    }
    let end2 = rest
        .iter()
        .position(|&b| !is_ident_cont(b))
        .unwrap_or(rest.len());
    if rest[..end2].eq_ignore_ascii_case(b"INTO") {
        return true;
    }
    rest = skip_sql_ws_comments(&rest[end2..]);
    if rest.first() == Some(&b';') {
        return false;
    }
    if !rest.is_empty() && is_ident_start(rest[0]) {
        let end3 = rest
            .iter()
            .position(|&b| !is_ident_cont(b))
            .unwrap_or(rest.len());
        if rest[..end3].eq_ignore_ascii_case(b"INTO") {
            return true;
        }
    }
    false
}

fn has_trailing_tokens_after_first_stmt(sql: &str) -> bool {
    let b = sql.as_bytes();
    let mut i = 0usize;
    let len = b.len();
    while i < len {
        match b[i] {
            b'-' if i + 1 < len && b[i + 1] == b'-' => {
                i += 2;
                while i < len && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < len { i + 2 } else { len };
            }
            b'\'' | b'"' | b'`' => {
                let quote = b[i];
                i += 1;
                while i < len {
                    if b[i] == quote {
                        i += 1;
                        if i < len && b[i] == quote {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'[' => {
                i += 1;
                while i < len && b[i] != b']' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            }
            b';' => {
                let prefix = &b[..i];
                if contains_trigger_keyword(prefix) {
                    i += 1;
                    continue;
                }
                return !skip_sql_ws_comments(&b[i + 1..]).is_empty();
            }
            _ => i += 1,
        }
    }
    false
}

fn contains_trigger_keyword(prefix: &[u8]) -> bool {
    let mut i = 0usize;
    let len = prefix.len();
    while i < len {
        match prefix[i] {
            b'-' if i + 1 < len && prefix[i + 1] == b'-' => {
                i += 2;
                while i < len && prefix[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && prefix[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(prefix[i] == b'*' && prefix[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < len { i + 2 } else { len };
            }
            b'\'' | b'"' | b'`' => {
                let quote = prefix[i];
                i += 1;
                while i < len {
                    if prefix[i] == quote {
                        i += 1;
                        if i < len && prefix[i] == quote {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'[' => {
                i += 1;
                while i < len && prefix[i] != b']' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            }
            b if is_ident_start(b) => {
                let start = i;
                while i < len && is_ident_cont(prefix[i]) {
                    i += 1;
                }
                if prefix[start..i].eq_ignore_ascii_case(b"TRIGGER") {
                    return true;
                }
            }
            _ => i += 1,
        }
    }
    false
}

struct AuthState {
    in_step: AtomicBool,
    vacuum_into: bool,
    denied_reason: Mutex<Option<&'static str>>,
}

impl AuthState {
    fn new(vacuum_into: bool) -> Arc<Self> {
        Arc::new(Self {
            in_step: AtomicBool::new(false),
            vacuum_into,
            denied_reason: Mutex::new(None),
        })
    }

    fn deny(&self, reason: &'static str) -> Authorization {
        let mut guard = self
            .denied_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(reason);
        }
        Authorization::Deny
    }

    fn denied(&self) -> Option<&'static str> {
        *self
            .denied_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn pragma_allowed(pragma_name: &str, argument: Option<&str>) -> bool {
    if pragma_name.eq_ignore_ascii_case("table_info")
        || pragma_name.eq_ignore_ascii_case("table_xinfo")
        || pragma_name.eq_ignore_ascii_case("index_list")
        || pragma_name.eq_ignore_ascii_case("index_info")
        || pragma_name.eq_ignore_ascii_case("index_xinfo")
        || pragma_name.eq_ignore_ascii_case("foreign_key_list")
        || pragma_name.eq_ignore_ascii_case("foreign_key_check")
        || pragma_name.eq_ignore_ascii_case("integrity_check")
        || pragma_name.eq_ignore_ascii_case("quick_check")
    {
        return true;
    }
    if argument.is_some() {
        return false;
    }
    pragma_name.eq_ignore_ascii_case("journal_mode")
        || pragma_name.eq_ignore_ascii_case("foreign_keys")
        || pragma_name.eq_ignore_ascii_case("user_version")
        || pragma_name.eq_ignore_ascii_case("application_id")
        || pragma_name.eq_ignore_ascii_case("busy_timeout")
        || pragma_name.eq_ignore_ascii_case("encoding")
        || pragma_name.eq_ignore_ascii_case("page_size")
        || pragma_name.eq_ignore_ascii_case("page_count")
        || pragma_name.eq_ignore_ascii_case("freelist_count")
        || pragma_name.eq_ignore_ascii_case("schema_version")
        || pragma_name.eq_ignore_ascii_case("data_version")
        || pragma_name.eq_ignore_ascii_case("synchronous")
        || pragma_name.eq_ignore_ascii_case("wal_autocheckpoint")
        || pragma_name.eq_ignore_ascii_case("table_list")
        || pragma_name.eq_ignore_ascii_case("compile_options")
}

fn eval_authorizer(state: &AuthState, ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Attach { filename } => {
            if state.in_step.load(Ordering::Relaxed) && !state.vacuum_into && filename.is_empty() {
                Authorization::Allow
            } else {
                state.deny("ATTACH is not permitted")
            }
        }
        AuthAction::Detach { database_name } => {
            if state.in_step.load(Ordering::Relaxed)
                && !state.vacuum_into
                && database_name.starts_with("vacuum_")
            {
                Authorization::Allow
            } else {
                state.deny("DETACH is not permitted")
            }
        }
        AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } => {
            if pragma_name.eq_ignore_ascii_case("temp_store")
                || pragma_name.eq_ignore_ascii_case("temp_store_directory")
            {
                state.deny("PRAGMA temp_store is not permitted")
            } else if pragma_allowed(pragma_name, pragma_value)
                || (state.in_step.load(Ordering::Relaxed)
                    && !state.vacuum_into
                    && ctx
                        .database_name
                        .is_some_and(|db| db.starts_with("vacuum_")))
            {
                Authorization::Allow
            } else {
                state.deny("PRAGMA is not permitted")
            }
        }
        AuthAction::Function { function_name }
            if function_name.eq_ignore_ascii_case("load_extension") =>
        {
            state.deny("load_extension is not permitted")
        }
        _ => Authorization::Allow,
    }
}

struct ClearAuthorizerGuard<'a>(&'a Connection);

impl Drop for ClearAuthorizerGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

const SQL_PROGRESS_INTERVAL: i32 = 10_000;
const SQL_BUSY_TIMEOUT_MS: u64 = 5_000;

thread_local! {
    static SQL_BUSY_STATE: RefCell<Option<(Option<Arc<std::sync::atomic::AtomicBool>>, std::time::Instant)>> =
        const { RefCell::new(None) };
}

fn cancel_aware_busy_handler(attempts: i32) -> bool {
    let keep_trying = SQL_BUSY_STATE.with(|cell| {
        let borrowed = cell.borrow();
        let Some((cancel, deadline)) = borrowed.as_ref() else {
            return false;
        };
        if cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            return false;
        }
        std::time::Instant::now() < *deadline
    });
    if !keep_trying {
        return false;
    }
    let delay_ms = (u64::from(attempts.clamp(0, 20) as u32) + 1).min(25);
    std::thread::sleep(Duration::from_millis(delay_ms));
    true
}

struct ClearProgressHandlerGuard<'a> {
    conn: &'a Connection,
    prev_busy: Option<(
        Option<Arc<std::sync::atomic::AtomicBool>>,
        std::time::Instant,
    )>,
}

impl<'a> ClearProgressHandlerGuard<'a> {
    fn install(conn: &'a Connection, cancel: Option<Arc<std::sync::atomic::AtomicBool>>) -> Self {
        let deadline = std::time::Instant::now() + Duration::from_millis(SQL_BUSY_TIMEOUT_MS);
        let prev_busy =
            SQL_BUSY_STATE.with(|cell| cell.borrow_mut().replace((cancel.clone(), deadline)));
        let _ = conn.busy_handler(Some(cancel_aware_busy_handler));
        let max_ticks = (MO_LIMIT_SQL_PROGRESS_STEPS / SQL_PROGRESS_INTERVAL as u64).max(1);
        let mut ticks = 0u64;
        let _ = conn.progress_handler(
            SQL_PROGRESS_INTERVAL,
            Some(move || {
                if cancel
                    .as_ref()
                    .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
                {
                    return true;
                }
                ticks = ticks.saturating_add(1);
                ticks > max_ticks
            }),
        );
        Self { conn, prev_busy }
    }
}

impl Drop for ClearProgressHandlerGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        let _ = self
            .conn
            .busy_timeout(Duration::from_millis(SQL_BUSY_TIMEOUT_MS));
        let prev = self.prev_busy.take();
        SQL_BUSY_STATE.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

#[cfg(unix)]
pub(crate) fn make_real_sqlite(
    heap: &Heap,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    folder_fd: BorrowedFd<'_>,
    protect_service_stores: bool,
    ty: u32,
) -> Result<Value, HostError> {
    if u64::from(open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
        return Err(HostError::Bug {
            reason: "too many folders open at once",
            detail: None,
        });
    }
    let fd = fcntl_dupfd_cloexec(folder_fd, 0).map_err(|_| HostError::Bug {
        reason: "too many folders open at once",
        detail: None,
    })?;
    open_folders.reserve(
        mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
        "too many folders open at once",
    )?;
    let root = RealSqliteRoot {
        fd,
        open_folders: std::sync::Arc::clone(open_folders),
        protect_service_stores,
    };
    Ok(heap.alloc_capability(Capability::Sqlite, ty, Rc::new(SqliteCap::Real(root)))?)
}

#[cfg(unix)]
pub(crate) fn worker_root(cap: &Value) -> Option<(OwnedFd, bool)> {
    match crate::downcast_cap::<SqliteCap>(cap, "Sqlite capability") {
        SqliteCap::Real(root) => fcntl_dupfd_cloexec(&root.fd, 0)
            .ok()
            .map(|fd| (fd, root.protect_service_stores)),
        SqliteCap::Fake(_) => None,
    }
}

pub(crate) fn fork_fake_sqlite(cap: &Value) -> Option<SharedFakeSqlite> {
    match crate::downcast_cap::<SqliteCap>(cap, "Sqlite capability") {
        SqliteCap::Fake(hub) => Some(SharedFakeSqlite(Rc::clone(hub))),
        #[cfg(unix)]
        SqliteCap::Real(_) => None,
    }
}

pub(crate) fn restore_fake_sqlite(
    heap: &Heap,
    ty: u32,
    shared: &SharedFakeSqlite,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::Sqlite,
        ty,
        Rc::new(SqliteCap::Fake(Rc::clone(&shared.0))),
    )?)
}

pub(crate) fn sqlite_fake(
    heap: &Heap,
    result_ty: u32,
    databases: Option<&Value>,
) -> Result<Value, HostError> {
    let mut entries: Vec<FakeSqliteEntry> = Vec::new();
    if let Some(databases) = databases {
        for (key_val, val_val) in databases.as_map().iter() {
            let key_bytes = key_val.as_text().as_bytes();
            if key_bytes.len() >= MO_LIMIT_HOST_PATH_SIZE as usize
                || key_bytes.contains(&0)
                || !plain_relative(key_bytes)
            {
                return Err(HostError::Bug {
                    reason: "invalid database path",
                    detail: None,
                });
            }
            let Ok(norm) = normalize_path(key_bytes) else {
                return Err(HostError::Bug {
                    reason: "invalid database path",
                    detail: None,
                });
            };
            if norm.is_empty() {
                return Err(HostError::Bug {
                    reason: "invalid database path",
                    detail: None,
                });
            }
            if entries.iter().any(|e| paths_overlap(&norm, &e.path)) {
                return Err(HostError::Bug {
                    reason: "conflicting database path",
                    detail: None,
                });
            }
            let raw_bytes = val_val.as_bytes();
            let mut entry = FakeSqliteEntry {
                path: norm,
                conn: None,
                raw: None,
                stats: Rc::new(RefCell::new(FakeQueryStats::default())),
            };
            if !raw_bytes.is_empty() {
                let valid_magic =
                    raw_bytes.len() >= 100 && &raw_bytes[..16] == b"SQLite format 3\0";
                let mut loaded = None;
                if valid_magic && let Ok(mut conn) = Connection::open_in_memory() {
                    let mut cursor = std::io::Cursor::new(raw_bytes);
                    if conn
                        .deserialize_read_exact(
                            rusqlite::MAIN_DB,
                            &mut cursor,
                            raw_bytes.len(),
                            false,
                        )
                        .is_ok()
                        && check_db_header(&conn, None).is_ok()
                    {
                        loaded = Some(Rc::new(RefCell::new(conn)));
                    }
                }
                if let Some(conn) = loaded {
                    entry.conn = Some(conn);
                } else {
                    entry.raw = Some(raw_bytes.to_vec());
                }
            }
            entries.push(entry);
        }
    }

    let hub = Rc::new(RefCell::new(FakeSqliteHub { entries }));
    Ok(heap.alloc_capability(Capability::Sqlite, result_ty, Rc::new(SqliteCap::Fake(hub)))?)
}

fn wrap_database(
    heap: &Heap,
    types: &TypeTable,
    open_databases: &std::sync::Arc<crate::HandleCounter>,
    result_ty: u32,
    handle: DbHandle,
) -> Result<Value, HostError> {
    if u64::from(open_databases.get()) >= MO_LIMIT_OPEN_DATABASES {
        return Err(HostError::Bug {
            reason: "too many databases open at once",
            detail: None,
        });
    }
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let db_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    open_databases.reserve(
        mo_def::limits::MO_LIMIT_OPEN_DATABASES,
        "too many databases open at once",
    )?;
    let cap = DatabaseCap {
        handle,
        open_databases: std::sync::Arc::clone(open_databases),
    };
    let db_val = heap.alloc_capability(Capability::Database, db_ty, Rc::new(cap))?;
    make_sqlite_ok(heap, types, result_ty, db_val)
}

fn open_ephemeral(
    heap: &Heap,
    types: &TypeTable,
    open_databases: &std::sync::Arc<crate::HandleCounter>,
    result_ty: u32,
    is_fake: bool,
) -> Result<Value, HostError> {
    if u64::from(open_databases.get()) >= MO_LIMIT_OPEN_DATABASES {
        return Err(HostError::Bug {
            reason: "too many databases open at once",
            detail: None,
        });
    }
    let conn = match Connection::open_in_memory() {
        Ok(c) => c,
        Err(ref e) if is_sqlite_nomem(e) => {
            return Err(HostError::OutOfMemory {
                value_bytes_limit: false,
            });
        }
        Err(e) => return error_failed(heap, types, result_ty, &sqlite_err_message(&e)),
    };
    if let Err(e) = configure_connection(&conn) {
        return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
    }
    let handle = if is_fake {
        DbHandle::Shared {
            conn: Rc::new(RefCell::new(conn)),
            stats: Rc::new(RefCell::new(FakeQueryStats::default())),
        }
    } else {
        DbHandle::Owned {
            conn: RefCell::new(Some(conn)),
            serialize_close: false,
        }
    };
    wrap_database(heap, types, open_databases, result_ty, handle)
}

fn open_fake(
    heap: &Heap,
    types: &TypeTable,
    open_databases: &std::sync::Arc<crate::HandleCounter>,
    hub: &Rc<RefCell<FakeSqliteHub>>,
    result_ty: u32,
    norm: &str,
) -> Result<Value, HostError> {
    let mut hub_mut = hub.borrow_mut();
    let found_idx = hub_mut.entries.iter().position(|e| e.path == norm);
    if found_idx.is_none() {
        for e in &hub_mut.entries {
            if norm.len() < e.path.len()
                && e.path.as_bytes()[norm.len()] == b'/'
                && e.path.starts_with(norm)
            {
                return error_failed(heap, types, result_ty, "is a folder");
            }
            if e.path.len() < norm.len()
                && norm.as_bytes()[e.path.len()] == b'/'
                && norm.starts_with(&e.path)
            {
                return error_failed(heap, types, result_ty, "not a folder");
            }
        }
    }

    if u64::from(open_databases.get()) >= MO_LIMIT_OPEN_DATABASES {
        return Err(HostError::Bug {
            reason: "too many databases open at once",
            detail: None,
        });
    }

    let (shared_conn, shared_stats) = if let Some(idx) = found_idx {
        let entry = &mut hub_mut.entries[idx];
        if entry.conn.is_none() && entry.raw.is_some() {
            return error_failed(heap, types, result_ty, "file is not a database");
        }
        let rc = if let Some(ref existing) = entry.conn {
            Rc::clone(existing)
        } else {
            let conn = Connection::open_in_memory().map_err(|_| HostError::OutOfMemory {
                value_bytes_limit: false,
            })?;
            configure_connection(&conn).map_err(|_| HostError::OutOfMemory {
                value_bytes_limit: false,
            })?;
            let rc = Rc::new(RefCell::new(conn));
            entry.conn = Some(Rc::clone(&rc));
            rc
        };
        (rc, Rc::clone(&entry.stats))
    } else {
        let conn = Connection::open_in_memory().map_err(|_| HostError::OutOfMemory {
            value_bytes_limit: false,
        })?;
        configure_connection(&conn).map_err(|_| HostError::OutOfMemory {
            value_bytes_limit: false,
        })?;
        let rc = Rc::new(RefCell::new(conn));
        let stats = Rc::new(RefCell::new(FakeQueryStats::default()));
        hub_mut.entries.push(FakeSqliteEntry {
            path: norm.to_string(),
            conn: Some(Rc::clone(&rc)),
            raw: None,
            stats: Rc::clone(&stats),
        });
        (rc, stats)
    };
    drop(hub_mut);

    wrap_database(
        heap,
        types,
        open_databases,
        result_ty,
        DbHandle::Shared {
            conn: shared_conn,
            stats: shared_stats,
        },
    )
}

#[cfg(unix)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal SQLite open helper forwards host state and resolved path parameters"
)]
fn open_real(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    open_databases: &std::sync::Arc<crate::HandleCounter>,
    sqlite_pool: Option<&SqlitePool>,
    root: &RealSqliteRoot,
    result_ty: u32,
    path_val: &Value,
    norm: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value, HostError> {
    if root.protect_service_stores && is_reserved_service_store_path(norm) {
        return error_failed(heap, types, result_ty, "reserved durable actor store path");
    }
    let (parent, leaf) = match norm.rfind('/') {
        Some(pos) => (&norm[..pos], &norm[pos + 1..]),
        None => (".", norm),
    };
    let resolved = match resolve_checked(
        resolver,
        root.fd.as_fd(),
        parent,
        PathMode::Folder,
        root.protect_service_stores,
    ) {
        Ok(r) => r,
        Err(perr) => return file_error_to_sqlite(heap, types, result_ty, path_val, perr),
    };
    let dir_fd = resolved.fd;
    if root.protect_service_stores
        && ProtectedStoreIds::collect(root.fd.as_fd()).target_is_protected(
            dir_fd.as_fd(),
            leaf,
            None,
        )
    {
        return error_failed(heap, types, result_ty, "reserved durable actor store path");
    }

    if let Err((outside, reason)) = check_leaf_and_sidecars(dir_fd.as_fd(), leaf) {
        return if outside {
            error_outside_folder(heap, types, result_ty, path_val)
        } else {
            error_failed(heap, types, result_ty, reason)
        };
    }

    let Some(dir_path) = dir_fd_path(dir_fd.as_fd(), true) else {
        return error_failed(heap, types, result_ty, "unable to resolve database folder");
    };
    let full_path = if dir_path == "/" {
        format!("/{leaf}")
    } else {
        format!("{dir_path}/{leaf}")
    };
    if full_path.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
        return error_failed(heap, types, result_ty, "path too long");
    }

    if u64::from(open_databases.get()) >= MO_LIMIT_OPEN_DATABASES {
        return Err(HostError::Bug {
            reason: "too many databases open at once",
            detail: None,
        });
    }

    if let Some(pool) = sqlite_pool
        && let (Ok(leaf_st), Ok(full_st)) = (
            statat(dir_fd.as_fd(), leaf, AtFlags::SYMLINK_NOFOLLOW),
            statat(CWD, full_path.as_str(), AtFlags::SYMLINK_NOFOLLOW),
        )
        && leaf_st.st_dev == full_st.st_dev
        && leaf_st.st_ino == full_st.st_ino
        && FileType::from_raw_mode(full_st.st_mode) == FileType::RegularFile
    {
        let key = SqlitePoolKey {
            dev: stat_id_to_u64(leaf_st.st_dev),
            ino: stat_id_to_u64(leaf_st.st_ino),
            full_path: full_path.clone(),
        };
        if let Some(conn) = pool.0.borrow_mut().take(&key) {
            return wrap_database(
                heap,
                types,
                open_databases,
                result_ty,
                DbHandle::Pooled {
                    conn: RefCell::new(Some(conn)),
                    key,
                    pool: Rc::clone(&pool.0),
                },
            );
        }
    }

    let open_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let guard = SQLITE_OPEN_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let created_new = match openat(
        dir_fd.as_fd(),
        leaf,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::from_bits_truncate(0o600),
    ) {
        Ok(fd) => {
            drop(fd);
            true
        }
        Err(Errno::EXIST) => false,
        Err(e) => {
            drop(guard);
            let after_outside = check_leaf_and_sidecars(dir_fd.as_fd(), leaf)
                .err()
                .is_some_and(|(o, _)| o);
            return if after_outside || e == Errno::LOOP {
                error_outside_folder(heap, types, result_ty, path_val)
            } else {
                error_failed(heap, types, result_ty, &e.to_string())
            };
        }
    };
    let conn = match Connection::open_with_flags(&full_path, open_flags) {
        Ok(c) => c,
        Err(e) => {
            if created_new {
                unlink_new_db_files(dir_fd.as_fd(), leaf);
            }
            drop(guard);
            let after_outside = check_leaf_and_sidecars(dir_fd.as_fd(), leaf)
                .err()
                .is_some_and(|(o, _)| o);
            if is_sqlite_nomem(&e) {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            return if after_outside {
                error_outside_folder(heap, types, result_ty, path_val)
            } else {
                error_failed(heap, types, result_ty, &sqlite_err_message(&e))
            };
        }
    };

    if let Err((outside, reason)) = check_leaf_and_sidecars(dir_fd.as_fd(), leaf) {
        drop(conn);
        if created_new {
            unlink_new_db_files(dir_fd.as_fd(), leaf);
        }
        drop(guard);
        return if outside {
            error_outside_folder(heap, types, result_ty, path_val)
        } else {
            error_failed(heap, types, result_ty, reason)
        };
    }

    let identity_res = match (
        statat(dir_fd.as_fd(), leaf, AtFlags::SYMLINK_NOFOLLOW),
        statat(CWD, full_path.as_str(), AtFlags::SYMLINK_NOFOLLOW),
    ) {
        (Ok(leaf_st), Ok(full_st)) => {
            if leaf_st.st_dev != full_st.st_dev
                || leaf_st.st_ino != full_st.st_ino
                || FileType::from_raw_mode(full_st.st_mode) != FileType::RegularFile
            {
                Err(true)
            } else if leaf_st.st_size > 0 && leaf_st.st_size < 100 {
                Err(false)
            } else {
                Ok((
                    stat_id_to_u64(leaf_st.st_dev),
                    stat_id_to_u64(leaf_st.st_ino),
                ))
            }
        }
        _ => Err(true),
    };
    let (dev, ino) = match identity_res {
        Ok(ids) => ids,
        Err(outside) => {
            drop(conn);
            if created_new {
                unlink_new_db_files(dir_fd.as_fd(), leaf);
            }
            drop(guard);
            return if outside {
                error_outside_folder(heap, types, result_ty, path_val)
            } else {
                error_failed(heap, types, result_ty, "file is not a database")
            };
        }
    };

    drop(guard);

    let _ = conn.busy_timeout(Duration::from_millis(SQL_BUSY_TIMEOUT_MS));
    if let Err(msg) = init_real_wal_connection(&conn, cancel) {
        let cleanup_guard = SQLITE_OPEN_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(conn);
        if created_new {
            unlink_new_db_files(dir_fd.as_fd(), leaf);
        }
        drop(cleanup_guard);
        return error_failed(heap, types, result_ty, &msg);
    }
    drop(dir_fd);

    let handle = if let Some(pool) = sqlite_pool {
        DbHandle::Pooled {
            conn: RefCell::new(Some(conn)),
            key: SqlitePoolKey {
                dev,
                ino,
                full_path,
            },
            pool: Rc::clone(&pool.0),
        }
    } else {
        DbHandle::Owned {
            conn: RefCell::new(Some(conn)),
            serialize_close: true,
        }
    };

    wrap_database(heap, types, open_databases, result_ty, handle)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SqlExecMode {
    Run,
    Raw,
    Query,
}

fn convert_params(heap: &Heap, types: &TypeTable, params: &Value) -> Vec<SqlParam> {
    let list = params.as_list();
    if list.is_empty() {
        return Vec::new();
    }
    let val_ty = find_sqlite_value_type(types);
    let cases = &types.get(val_ty).cases;
    let mut out = Vec::with_capacity(list.len());
    for elem in list.iter() {
        let tag = elem.as_tag();
        let cname = cases[tag as usize].name.as_str();
        let v = match cname {
            "Null" => SqlParam::Null,
            "Integer" => {
                let p = heap.extract_case_field(types, val_ty, elem, tag, 0);
                SqlParam::Integer(p.as_int())
            }
            "Real" => {
                let p = heap.extract_case_field(types, val_ty, elem, tag, 0);
                SqlParam::Real(p.as_float())
            }
            "String" => {
                let p = heap.extract_case_field(types, val_ty, elem, tag, 0);
                SqlParam::Text(p.as_text().to_string())
            }
            "Blob" => {
                let p = heap.extract_case_field(types, val_ty, elem, tag, 0);
                SqlParam::Blob(p.as_bytes().to_vec())
            }
            other => unreachable!("unknown Sqlite.Value case {other}"),
        };
        out.push(v);
    }
    out
}

fn read_row_value(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    val_ty: u32,
    vref: ValueRef<'_>,
) -> Result<Result<Value, Value>, HostError> {
    match vref {
        ValueRef::Null => {
            let tag = find_case_tag(types, val_ty, "Null");
            Ok(Ok(heap.make_case(types, val_ty, tag, Vec::new())?))
        }
        ValueRef::Integer(n) => {
            let tag = find_case_tag(types, val_ty, "Integer");
            Ok(Ok(heap.make_case(
                types,
                val_ty,
                tag,
                vec![Value::Int(n)],
            )?))
        }
        ValueRef::Real(x) => {
            let tag = find_case_tag(types, val_ty, "Real");
            Ok(Ok(heap.make_case(
                types,
                val_ty,
                tag,
                vec![Value::Float(x)],
            )?))
        }
        ValueRef::Text(bytes) => {
            let Ok(s) = std::str::from_utf8(bytes) else {
                let err = error_failed(heap, types, result_ty, "result text is not valid UTF-8")?;
                return Ok(Err(err));
            };
            let text_val = heap.alloc_text(s.to_string())?;
            let tag = find_case_tag(types, val_ty, "String");
            Ok(Ok(heap.make_case(types, val_ty, tag, vec![text_val])?))
        }
        ValueRef::Blob(bytes) => {
            let blob_val = heap.alloc_bytes(bytes.to_vec())?;
            let tag = find_case_tag(types, val_ty, "Blob");
            Ok(Ok(heap.make_case(types, val_ty, tag, vec![blob_val])?))
        }
    }
}

fn exec_sql(
    heap: &Heap,
    types: &TypeTable,
    mode: SqlExecMode,
    result_ty: u32,
    args: &[Value],
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Value, HostError> {
    let db_cap = crate::downcast_cap::<DatabaseCap>(&args[0], "Sqlite.Database capability");
    let sql = args[1].as_text();
    let sql_bytes = sql.as_bytes();
    if sql_bytes.len() as u64 > MO_LIMIT_SQL_BYTES {
        return error_failed(heap, types, result_ty, "SQL statement too large");
    }
    if sql_bytes.contains(&0) {
        return error_failed(heap, types, result_ty, "SQL contains NUL byte");
    }
    if args[2].as_list().len() as u64 > MO_LIMIT_SQL_PARAMETERS {
        return error_failed(heap, types, result_ty, "too many SQL parameters");
    }
    if skip_sql_ws_comments(sql_bytes).is_empty() {
        return error_failed(heap, types, result_ty, "empty SQL statement");
    }

    let auth = AuthState::new(sql_is_vacuum_into(sql));

    db_cap.with_conn(|conn| {
        let auth_cb = Arc::clone(&auth);
        let _ = conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            eval_authorizer(&auth_cb, ctx)
        }));
        let _clear_guard = ClearAuthorizerGuard(conn);
        let _progress_guard = ClearProgressHandlerGuard::install(conn, cancel);

        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(e) => {
                if let Some(denied) = auth.denied() {
                    return error_not_permitted(heap, types, result_ty, Some(denied));
                }
                if is_sqlite_auth(&e) {
                    return error_not_permitted(heap, types, result_ty, None);
                }
                if matches!(e, rusqlite::Error::MultipleStatement) {
                    return error_failed(
                        heap,
                        types,
                        result_ty,
                        "multiple SQL statements are not permitted",
                    );
                }
                if is_sqlite_nomem(&e) {
                    return Err(HostError::OutOfMemory {
                        value_bytes_limit: false,
                    });
                }
                return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
            }
        };

        if has_trailing_tokens_after_first_stmt(sql) {
            return error_failed(
                heap,
                types,
                result_ty,
                "multiple SQL statements are not permitted",
            );
        }

        let expected_params = stmt.parameter_count();
        let supplied_params = args[2].as_list().len();
        if supplied_params != expected_params {
            return error_failed(heap, types, result_ty, "SQL parameter count mismatch");
        }
        let sql_params = convert_params(heap, types, &args[2]);
        for (idx, param) in sql_params.iter().enumerate() {
            if let Err(e) = stmt.raw_bind_parameter(idx + 1, param) {
                if is_sqlite_nomem(&e) {
                    return Err(HostError::OutOfMemory {
                        value_bytes_limit: false,
                    });
                }
                return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
            }
        }

        if let DbHandle::Shared { stats, .. } = &db_cap.handle {
            let mut st = stats.borrow_mut();
            if mode == SqlExecMode::Query {
                st.query_count = st.query_count.saturating_add(1);
            } else {
                st.exec_count = st.exec_count.saturating_add(1);
            }
            if st.statements.len() < MO_LIMIT_SQL_STATS_STATEMENTS as usize {
                st.statements.push_back(args[1].as_text().to_owned());
            }
        }

        auth.in_step.store(true, Ordering::Relaxed);

        if mode != SqlExecMode::Query {
            let total_before = conn.total_changes();
            let step_res: Result<(), rusqlite::Error> = (|| {
                let mut rows = stmt.raw_query();
                while rows.next()?.is_some() {}
                Ok(())
            })();
            let fin_res = stmt.finalize();

            if let Some(denied) = auth.denied() {
                return error_not_permitted(heap, types, result_ty, Some(denied));
            }
            if let Err(e) = step_res {
                if is_sqlite_auth(&e) {
                    return error_not_permitted(heap, types, result_ty, None);
                }
                if is_sqlite_nomem(&e) {
                    return Err(HostError::OutOfMemory {
                        value_bytes_limit: false,
                    });
                }
                return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
            }
            if let Err(e) = fin_res {
                if is_sqlite_auth(&e) {
                    return error_not_permitted(heap, types, result_ty, None);
                }
                if is_sqlite_nomem(&e) {
                    return Err(HostError::OutOfMemory {
                        value_bytes_limit: false,
                    });
                }
                return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
            }

            if mode == SqlExecMode::Raw {
                let changes = (conn.total_changes() - total_before) as i64;
                let last_id = conn.last_insert_rowid();
                let ok_tag = find_case_tag(types, result_ty, "Ok");
                let exec_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
                let layout = types
                    .find_record_layout(exec_ty)
                    .ok_or(HostError::Internal {
                        reason: "missing record layout for Sqlite.ExecResult",
                    })?;
                let rec = heap.construct(
                    types,
                    layout,
                    vec![Value::Int(changes), Value::Int(last_id)],
                )?;
                return make_sqlite_ok(heap, types, result_ty, rec);
            }
            return make_sqlite_ok(heap, types, result_ty, Value::Unit);
        }

        let ok_tag = find_case_tag(types, result_ty, "Ok");
        let rows_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
        let col_field = find_record_field(types, rows_ty, "columns");
        let rows_field = find_record_field(types, rows_ty, "rows");
        let list_list_val_ty = types.get(rows_ty).fields[rows_field].ty;
        let list_val_ty = types.get(list_list_val_ty).parameters[0];
        let val_ty = types.get(list_val_ty).parameters[0];

        let col_count = stmt.column_count();
        let mut columns = VecDeque::with_capacity(col_count);
        for c in 0..col_count {
            let cname = match stmt.column_name(c) {
                Ok(name) => name,
                Err(rusqlite::Error::Utf8Error(..)) => {
                    return error_failed(heap, types, result_ty, "column name is not valid UTF-8");
                }
                Err(_) => "",
            };
            columns.push_back(heap.alloc_text(cname.to_string())?);
        }
        let columns_val = heap.alloc_list(columns)?;

        let mut rows_vec: VecDeque<Value> = VecDeque::new();
        let mut step_err: Option<rusqlite::Error> = None;
        let mut value_err: Option<Value> = None;
        {
            let mut rows = stmt.raw_query();
            loop {
                match rows.next() {
                    Ok(Some(row)) => {
                        let mut row_items = VecDeque::with_capacity(col_count);
                        for c in 0..col_count {
                            let vref = match row.get_ref(c) {
                                Ok(v) => v,
                                Err(e) => {
                                    step_err = Some(e);
                                    break;
                                }
                            };
                            match read_row_value(heap, types, result_ty, val_ty, vref)? {
                                Ok(v) => row_items.push_back(v),
                                Err(err_val) => {
                                    value_err = Some(err_val);
                                    break;
                                }
                            }
                        }
                        if step_err.is_some() || value_err.is_some() {
                            break;
                        }
                        rows_vec.push_back(heap.alloc_list(row_items)?);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        step_err = Some(e);
                        break;
                    }
                }
            }
        }
        let fin_res = stmt.finalize();

        if let Some(err_val) = value_err {
            return Ok(err_val);
        }
        if let Some(denied) = auth.denied() {
            return error_not_permitted(heap, types, result_ty, Some(denied));
        }
        if let Some(e) = step_err {
            if is_sqlite_auth(&e) {
                return error_not_permitted(heap, types, result_ty, None);
            }
            if is_sqlite_nomem(&e) {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
        }
        if let Err(e) = fin_res {
            if is_sqlite_auth(&e) {
                return error_not_permitted(heap, types, result_ty, None);
            }
            if is_sqlite_nomem(&e) {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
        }

        let rows_list_val = heap.alloc_list(rows_vec)?;
        let mut rec_fields = vec![Value::Unit; 2];
        rec_fields[col_field] = columns_val;
        rec_fields[rows_field] = rows_list_val;
        #[expect(
            clippy::expect_used,
            reason = "verified bytecode guarantees Sqlite.Rows record layout"
        )]
        let layout = types
            .find_record_layout(rows_ty)
            .expect("Sqlite.Rows record layout");
        let rec = heap.construct(types, layout, rec_fields)?;
        make_sqlite_ok(heap, types, result_ty, rec)
    })
}

fn exec_batch(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    args: &[Value],
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Value, HostError> {
    let db_cap = crate::downcast_cap::<DatabaseCap>(&args[0], "Sqlite.Database capability");
    let sql = args[1].as_text();
    let sql_bytes = sql.as_bytes();
    if sql_bytes.len() as u64 > MO_LIMIT_SQL_BYTES {
        return error_failed(heap, types, result_ty, "SQL statement too large");
    }
    if sql_bytes.contains(&0) {
        return error_failed(heap, types, result_ty, "SQL contains NUL byte");
    }

    let auth = AuthState::new(true);

    db_cap.with_conn(|conn| {
        let auth_cb = Arc::clone(&auth);
        let _ = conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            eval_authorizer(&auth_cb, ctx)
        }));
        let _clear_guard = ClearAuthorizerGuard(conn);
        let _progress_guard = ClearProgressHandlerGuard::install(conn, cancel);

        if let DbHandle::Shared { stats, .. } = &db_cap.handle {
            let mut st = stats.borrow_mut();
            st.exec_count = st.exec_count.saturating_add(1);
            if st.statements.len() < MO_LIMIT_SQL_STATS_STATEMENTS as usize {
                st.statements.push_back(args[1].as_text().to_owned());
            }
        }

        if let Err(e) = conn.execute_batch(sql) {
            if let Some(denied) = auth.denied() {
                return error_not_permitted(heap, types, result_ty, Some(denied));
            }
            if is_sqlite_auth(&e) {
                return error_not_permitted(heap, types, result_ty, None);
            }
            if is_sqlite_nomem(&e) {
                return Err(HostError::OutOfMemory {
                    value_bytes_limit: false,
                });
            }
            return error_failed(heap, types, result_ty, &sqlite_err_message(&e));
        }
        if let Some(denied) = auth.denied() {
            return error_not_permitted(heap, types, result_ty, Some(denied));
        }
        make_sqlite_ok(heap, types, result_ty, Value::Unit)
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "host dispatcher passes platform state and optional connection pool cleanly"
)]
pub(crate) fn call_sqlite(
    heap: &Heap,
    types: &TypeTable,
    #[cfg(unix)] resolver: &mut ResolverState,
    #[cfg(unix)] sqlite_pool: Option<&SqlitePool>,
    open_databases: &std::sync::Arc<crate::HandleCounter>,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Value, HostError> {
    match op {
        HostOpId::SqliteOpen => {
            let cap = crate::downcast_cap::<SqliteCap>(&args[0], "Sqlite capability");
            let raw = args[1].as_text();
            if raw == ":memory:" {
                let is_fake = matches!(cap, SqliteCap::Fake(_));
                return open_ephemeral(heap, types, open_databases, result_ty, is_fake);
            }
            let norm = match normalize_path(raw.as_bytes()) {
                Ok(n) => n,
                Err(nerr) => return file_error_to_sqlite(heap, types, result_ty, &args[1], nerr),
            };
            if norm.is_empty() {
                return error_failed(heap, types, result_ty, "is a folder");
            }
            match cap {
                SqliteCap::Fake(hub) => {
                    open_fake(heap, types, open_databases, hub, result_ty, &norm)
                }
                #[cfg(unix)]
                SqliteCap::Real(root) => open_real(
                    heap,
                    types,
                    resolver,
                    open_databases,
                    sqlite_pool,
                    root,
                    result_ty,
                    &args[1],
                    &norm,
                    cancel.as_deref(),
                ),
            }
        }
        HostOpId::SqliteRun => exec_sql(heap, types, SqlExecMode::Run, result_ty, args, cancel),
        HostOpId::SqliteExecBatch => exec_batch(heap, types, result_ty, args, cancel),
        HostOpId::SqliteExecute => exec_sql(heap, types, SqlExecMode::Raw, result_ty, args, cancel),
        HostOpId::SqliteQuery => exec_sql(heap, types, SqlExecMode::Query, result_ty, args, cancel),
        HostOpId::SqliteStats => {
            let db_cap = crate::downcast_cap::<DatabaseCap>(&args[0], "Sqlite.Database capability");
            let DbHandle::Shared { stats, .. } = &db_cap.handle else {
                return Err(HostError::Bug {
                    reason: "Sqlite.Database.stats is only available on fake or in-memory test databases",
                    detail: None,
                });
            };
            let st = stats.borrow();
            let mut items = VecDeque::with_capacity(st.statements.len());
            for stmt in &st.statements {
                items.push_back(heap.alloc_text(stmt.clone())?);
            }
            let stmts_val = heap.alloc_list(items)?;
            let layout = types
                .find_record_layout(result_ty)
                .ok_or(HostError::Internal {
                    reason: "missing record layout for Sqlite.QueryStats",
                })?;
            Ok(heap.construct(
                types,
                layout,
                vec![
                    Value::Int(st.query_count),
                    Value::Int(st.exec_count),
                    stmts_val,
                ],
            )?)
        }
        HostOpId::SqliteResetStats => {
            let db_cap = crate::downcast_cap::<DatabaseCap>(&args[0], "Sqlite.Database capability");
            let DbHandle::Shared { stats, .. } = &db_cap.handle else {
                return Err(HostError::Bug {
                    reason: "Sqlite.Database.reset_stats is only available on fake or in-memory test databases",
                    detail: None,
                });
            };
            *stats.borrow_mut() = FakeQueryStats::default();
            Ok(Value::Unit)
        }
        _ => unreachable!("non-sqlite hostop routed to sqlite module"),
    }
}

pub(crate) struct WorkerDbLoan {
    conn: Option<Connection>,
    serialize_close: bool,
}

impl Drop for WorkerDbLoan {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if self.serialize_close {
                let _guard = SQLITE_OPEN_MUTEX
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(conn);
            } else {
                drop(conn);
            }
        }
    }
}

pub(crate) struct OpenedRealDatabase {
    conn: Option<Connection>,
    serialize_close: bool,
    open_databases: Option<std::sync::Arc<crate::HandleCounter>>,
}

impl Drop for OpenedRealDatabase {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if self.serialize_close {
                let _guard = SQLITE_OPEN_MUTEX
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(conn);
            } else {
                drop(conn);
            }
        }
        if let Some(counter) = self.open_databases.take() {
            counter.release();
        }
    }
}

pub(crate) fn take_worker_database(value: &Value) -> Option<(u32, WorkerDbLoan)> {
    let cap_obj = value.as_capability();
    let db = cap_obj.inner.downcast_ref::<DatabaseCap>()?;
    match &db.handle {
        DbHandle::Owned {
            conn,
            serialize_close,
        } => {
            let taken = conn.borrow_mut().take()?;
            Some((
                cap_obj.type_idx,
                WorkerDbLoan {
                    conn: Some(taken),
                    serialize_close: *serialize_close,
                },
            ))
        }
        #[cfg(unix)]
        DbHandle::Pooled { conn, .. } => {
            let taken = conn.borrow_mut().take()?;
            Some((
                cap_obj.type_idx,
                WorkerDbLoan {
                    conn: Some(taken),
                    serialize_close: true,
                },
            ))
        }
        DbHandle::Shared { .. } => None,
    }
}

pub(crate) fn restore_worker_loan_on_worker(
    heap: &Heap,
    ty: u32,
    loan: &mut WorkerDbLoan,
) -> Result<Value, HostError> {
    let Some(conn) = loan.conn.take() else {
        return Err(HostError::Internal {
            reason: "worker SQLite connection missing",
        });
    };
    let cap = DatabaseCap {
        handle: DbHandle::Owned {
            conn: RefCell::new(Some(conn)),
            serialize_close: loan.serialize_close,
        },
        open_databases: std::sync::Arc::new(crate::HandleCounter::new(1)),
    };
    Ok(heap.alloc_capability(Capability::Database, ty, Rc::new(cap))?)
}

pub(crate) fn reclaim_worker_loan(val: &Value, serialize_close: bool) -> Option<WorkerDbLoan> {
    let db = value_database_cap(val)?;
    if let DbHandle::Owned { conn, .. } = &db.handle {
        let taken = conn.borrow_mut().take()?;
        return Some(WorkerDbLoan {
            conn: Some(taken),
            serialize_close,
        });
    }
    None
}

pub(crate) fn return_worker_database(target: &Value, mut loan: WorkerDbLoan) {
    let Some(conn) = loan.conn.take() else {
        return;
    };
    let Some(db) = value_database_cap(target) else {
        return;
    };
    match &db.handle {
        DbHandle::Owned { conn: slot, .. } => {
            *slot.borrow_mut() = Some(conn);
        }
        #[cfg(unix)]
        DbHandle::Pooled { conn: slot, .. } => {
            *slot.borrow_mut() = Some(conn);
        }
        DbHandle::Shared { .. } => {}
    }
}

fn value_database_cap(val: &Value) -> Option<&DatabaseCap> {
    val.as_capability().inner.downcast_ref::<DatabaseCap>()
}

pub(crate) fn extract_opened_database(
    types: &TypeTable,
    result_ty: u32,
    val: &Value,
) -> Option<OpenedRealDatabase> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let Value::ChoiceRef { tag, payload } = val else {
        return None;
    };
    if *tag != ok_tag {
        return None;
    }
    let cap_val = Value::Ref(payload.clone());
    let db = value_database_cap(&cap_val)?;
    let DbHandle::Owned {
        conn,
        serialize_close,
    } = &db.handle
    else {
        return None;
    };
    let taken = conn.borrow_mut().take()?;
    let open_databases = std::sync::Arc::clone(&db.open_databases);
    open_databases
        .reserve(
            MO_LIMIT_OPEN_DATABASES + 1,
            "too many databases open at once",
        )
        .ok()?;
    Some(OpenedRealDatabase {
        conn: Some(taken),
        serialize_close: *serialize_close,
        open_databases: Some(open_databases),
    })
}

pub(crate) fn wrap_opened_database(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    mut opened: OpenedRealDatabase,
) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let db_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let Some(conn) = opened.conn.take() else {
        return Err(HostError::Internal {
            reason: "opened SQLite connection missing",
        });
    };
    let Some(counter) = opened.open_databases.take() else {
        return Err(HostError::Internal {
            reason: "opened SQLite handle reservation missing",
        });
    };
    let serialize_close = opened.serialize_close;
    let cap = DatabaseCap {
        handle: DbHandle::Owned {
            conn: RefCell::new(Some(conn)),
            serialize_close,
        },
        open_databases: counter,
    };
    let db_val = heap.alloc_capability(Capability::Database, db_ty, Rc::new(cap))?;
    make_sqlite_ok(heap, types, result_ty, db_val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_keyword_scanner_ignores_strings_and_comments_and_limits_apply() {
        assert!(has_trailing_tokens_after_first_stmt("SELECT 'TRIGGER';;"));
        assert!(has_trailing_tokens_after_first_stmt(
            "SELECT \"TRIGGER\"; SELECT 2"
        ));
        assert!(has_trailing_tokens_after_first_stmt(
            "SELECT /* TRIGGER */ 1;;"
        ));
        assert!(has_trailing_tokens_after_first_stmt(
            "-- TRIGGER\nSELECT 1; SELECT 2"
        ));
        assert!(!has_trailing_tokens_after_first_stmt(
            "CREATE TRIGGER t AFTER INSERT ON a BEGIN INSERT INTO b VALUES(1); END;"
        ));

        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        configure_connection(&conn).expect("configure_connection");
        assert_eq!(
            conn.limit(Limit::SQLITE_LIMIT_SQL_LENGTH),
            Ok(i32::try_from(MO_LIMIT_SQL_BYTES).unwrap_or(i32::MAX))
        );
        assert_eq!(
            conn.limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER),
            Ok(i32::try_from(MO_LIMIT_SQL_PARAMETERS).unwrap_or(i32::MAX))
        );
        assert!(conn.limit(Limit::SQLITE_LIMIT_LENGTH).is_ok_and(|n| n > 0));
        assert_eq!(conn.limit(Limit::SQLITE_LIMIT_ATTACHED), Ok(1));
    }

    #[test]
    fn sqlite_pool_eviction_rollback_on_drop_and_sql_helpers() {
        assert!(paths_overlap("/a/b", "/a/b"));
        assert!(paths_overlap("/a", "/a/b/c"));
        assert!(paths_overlap("/a/b/c", "/a"));
        assert!(!paths_overlap("/a/bc", "/a/b"));

        assert_eq!(
            skip_sql_ws_comments(b"  -- line comment\n/* block */ SELECT 1"),
            b"SELECT 1"
        );
        assert_eq!(skip_sql_ws_comments(b"/* unterminated"), b"");

        #[cfg(unix)]
        {
            let pool = SqlitePool::new();
            let k1 = SqlitePoolKey {
                dev: 1,
                ino: 1,
                full_path: "/tmp/a.db".to_string(),
            };
            pool.0
                .borrow_mut()
                .put(k1.clone(), Connection::open_in_memory().expect("mem1"));
            pool.0
                .borrow_mut()
                .put(k1.clone(), Connection::open_in_memory().expect("mem2"));
            assert!(pool.0.borrow_mut().take(&k1).is_some());
            assert!(pool.0.borrow_mut().take(&k1).is_none());

            for i in 0..=(MO_LIMIT_OPEN_DATABASES + 2) {
                let key = SqlitePoolKey {
                    dev: 1,
                    ino: i,
                    full_path: format!("/tmp/db-{i}.db"),
                };
                pool.0
                    .borrow_mut()
                    .put(key, Connection::open_in_memory().expect("mem"));
            }
            assert_eq!(
                pool.0.borrow().entries.len(),
                MO_LIMIT_OPEN_DATABASES as usize
            );
            pool.clear();
            assert!(pool.0.borrow().entries.is_empty());

            let counter = Arc::new(crate::HandleCounter::new(0));
            counter.reserve(8, "limit").expect("reserve");
            let conn = Connection::open_in_memory().expect("tx mem");
            conn.execute_batch("CREATE TABLE t(x INT); BEGIN; INSERT INTO t VALUES(1);")
                .expect("begin tx");
            let tx_key = SqlitePoolKey {
                dev: 2,
                ino: 9,
                full_path: "/tmp/tx.db".to_string(),
            };
            let cap = DatabaseCap {
                handle: DbHandle::Pooled {
                    conn: RefCell::new(Some(conn)),
                    key: tx_key.clone(),
                    pool: Rc::clone(&pool.0),
                },
                open_databases: Arc::clone(&counter),
            };
            drop(cap);
            let returned = pool.0.borrow_mut().take(&tx_key).expect("returned to pool");
            assert!(returned.is_autocommit());
            let count: i64 = returned
                .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                .expect("count");
            assert_eq!(count, 0);

            let dir = std::env::temp_dir().join(format!("mo-sql-wal-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let db_path = dir.join("wal.db");
            let real_conn = Connection::open(&db_path).expect("open wal");
            init_real_wal_connection(&real_conn, None).expect("init wal");
            drop(real_conn);
            let dir_fd = crate::real_files::open_root_dir(&dir).expect("open dir");
            assert!(check_leaf_and_sidecars(dir_fd.as_fd(), "wal.db").is_ok());
            assert!(
                check_leaf_and_sidecars(
                    dir_fd.as_fd(),
                    &"x".repeat(MO_LIMIT_HOST_PATH_SIZE as usize)
                )
                .is_err()
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn progress_handler_interrupts_long_query_when_cancelled() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let conn = Connection::open_in_memory().expect("mem db");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let _guard = ClearProgressHandlerGuard::install(&conn, Some(Arc::clone(&cancel)));
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            cancel_bg.store(true, Ordering::Release);
        });

        let start = Instant::now();
        let res: Result<i64, _> = conn.query_row(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000) SELECT count(*) FROM cnt",
            [],
            |row| row.get(0),
        );
        let elapsed = start.elapsed();
        let _ = trigger.join();

        assert!(
            res.is_err(),
            "expected long recursive query to be interrupted"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "cancelled sqlite query took too long: {elapsed:?}"
        );
    }
}
