use mo_def::limits::{
    MO_LIMIT_FAILURE_KIND_BYTES, MO_LIMIT_FAILURE_MESSAGE_BYTES, MO_LIMIT_FAILURE_RECORDS,
    MO_LIMIT_FAILURE_STORE_BYTES, MO_LIMIT_FAILURE_VIEW_RECORDS,
};
use rusqlite::{OptionalExtension, params};

use crate::binary::failure::{FAILURE_ID_OFFSET, read_failure_record};

use super::{
    STORE_FRAME_BYTES, ServiceStore, StoreRecord, StoreRecordKind, StoreStatus, decode_frame,
    encode_frame, map_sqlite_error,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStatus {
    Ok(u64),
    Refused,
    Damaged,
    Unsafe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFailure {
    pub id: u64,
    pub kind: String,
    pub first: bool,
    pub state: StoreRecord,
    pub state_bytes: usize,
    pub message: StoreRecord,
}

struct FailureRowMeta {
    id: u64,
    bytes: usize,
    first: bool,
    same_kind: bool,
    kind: String,
}

fn kind_valid(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() as u64 <= MO_LIMIT_FAILURE_KIND_BYTES
        && !kind.as_bytes().contains(&0)
}

#[derive(Debug, Clone, Copy)]
enum PairCheck {
    Ok,
    Damaged,
    Io,
}

impl ServiceStore {
    fn check_failure_pairs_complete(&self) -> PairCheck {
        let sql = format!(
            "SELECT (SELECT count(*) FROM (SELECT id FROM failure LIMIT {})),\
             (SELECT count(*) FROM (SELECT id FROM failure_state LIMIT {}))",
            MO_LIMIT_FAILURE_RECORDS + 1,
            MO_LIMIT_FAILURE_RECORDS + 1
        );
        let counts: Result<(i64, i64), _> = self
            .conn
            .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)));
        let Ok((fc, sc)) = counts else {
            return PairCheck::Io;
        };
        if fc < 0 || fc as u64 > MO_LIMIT_FAILURE_RECORDS || fc != sc {
            return PairCheck::Damaged;
        }
        let orphan: Result<Option<i64>, _> = self
            .conn
            .query_row(
                "SELECT 1 FROM failure f LEFT JOIN failure_state s ON f.id=s.id \
                 WHERE s.id IS NULL OR f.id<=0 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional();
        match orphan {
            Ok(None) => PairCheck::Ok,
            Ok(Some(_)) => PairCheck::Damaged,
            Err(_) => PairCheck::Io,
        }
    }

    fn scan_failure_rows(
        &self,
        target_kind: &str,
    ) -> Result<(Vec<FailureRowMeta>, usize), PairCheck> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT f.id,f.kind,f.first,length(f.message)+length(s.record) \
                 FROM failure f JOIN failure_state s ON f.id=s.id ORDER BY f.id",
            )
            .map_err(|_| PairCheck::Io)?;
        let mut rows = stmt.query([]).map_err(|_| PairCheck::Io)?;
        let mut out = Vec::new();
        let mut total = 0usize;
        while let Some(row) = rows.next().map_err(|_| PairCheck::Io)? {
            let id: i64 = row.get(0).map_err(|_| PairCheck::Damaged)?;
            let kind: String = row.get(1).map_err(|_| PairCheck::Damaged)?;
            let first: i64 = row.get(2).map_err(|_| PairCheck::Damaged)?;
            let bytes: i64 = row.get(3).map_err(|_| PairCheck::Damaged)?;
            if out.len() as u64 == MO_LIMIT_FAILURE_RECORDS
                || id <= 0
                || !kind_valid(&kind)
                || bytes <= 0
                || bytes as u64 > MO_LIMIT_FAILURE_STORE_BYTES
                || (first != 0 && first != 1)
                || (bytes as usize) > (MO_LIMIT_FAILURE_STORE_BYTES as usize).saturating_sub(total)
            {
                return Err(PairCheck::Damaged);
            }
            total += bytes as usize;
            let same_kind = kind == target_kind;
            out.push(FailureRowMeta {
                id: id as u64,
                bytes: bytes as usize,
                first: first != 0,
                same_kind,
                kind,
            });
        }
        Ok((out, total))
    }

    pub fn capture_failure(
        &mut self,
        kind: &str,
        state: &StoreRecord,
        message: &StoreRecord,
    ) -> CaptureStatus {
        if self.is_unsafe {
            return CaptureStatus::Unsafe;
        }
        if !kind_valid(kind)
            || state.kind != StoreRecordKind::FailureState
            || message.kind != StoreRecordKind::FailureMessage
            || message.bytes.len() < FAILURE_ID_OFFSET + 8
            || message.bytes.len() as u64 > MO_LIMIT_FAILURE_MESSAGE_BYTES
            || state.sequence != message.sequence
            || state.image != message.image
        {
            return CaptureStatus::Refused;
        }
        let Some(state_frame) = encode_frame(state.kind, state.sequence, state.image, &state.bytes)
        else {
            return CaptureStatus::Refused;
        };
        let entry_bytes = state_frame.len() + message.bytes.len() + STORE_FRAME_BYTES;
        if entry_bytes as u64 > MO_LIMIT_FAILURE_STORE_BYTES {
            return CaptureStatus::Refused;
        }

        if self.conn.execute_batch("BEGIN IMMEDIATE").is_err() {
            return self.rollback_capture(CaptureStatus::Refused);
        }

        match self.check_failure_pairs_complete() {
            PairCheck::Ok => {}
            PairCheck::Damaged => return self.rollback_capture(CaptureStatus::Damaged),
            PairCheck::Io => return self.rollback_capture(CaptureStatus::Refused),
        }

        let (mut rows, mut total) = match self.scan_failure_rows(kind) {
            Ok(v) => v,
            Err(PairCheck::Damaged) => return self.rollback_capture(CaptureStatus::Damaged),
            Err(PairCheck::Io | PairCheck::Ok) => {
                return self.rollback_capture(CaptureStatus::Refused);
            }
        };

        let next_id = rows.last().map_or(1u64, |r| r.id.saturating_add(1));
        if next_id > i64::MAX as u64 {
            return self.rollback_capture(CaptureStatus::Refused);
        }

        let mut patched_msg = message.bytes.clone();
        patched_msg[FAILURE_ID_OFFSET..FAILURE_ID_OFFSET + 8]
            .copy_from_slice(&next_id.to_le_bytes());
        if read_failure_record(&patched_msg).is_none() {
            return self.rollback_capture(CaptureStatus::Refused);
        }
        let Some(msg_frame) =
            encode_frame(message.kind, message.sequence, message.image, &patched_msg)
        else {
            return self.rollback_capture(CaptureStatus::Refused);
        };
        let need_bytes = state_frame.len() + msg_frame.len();

        let mut same_count = 0usize;
        let mut has_first_same = false;
        for r in &rows {
            if r.same_kind {
                same_count += 1;
                if r.first {
                    has_first_same = true;
                }
            }
        }
        let is_first = !has_first_same;
        let mut drop_ids: Vec<u64> = Vec::new();
        let mut evicted_kinds_delta = 0u64;

        if same_count >= 2 {
            let mut i = 0usize;
            while i < rows.len() {
                if rows[i].same_kind && !rows[i].first {
                    let removed = rows.remove(i);
                    total = total.saturating_sub(removed.bytes);
                    drop_ids.push(removed.id);
                } else {
                    i += 1;
                }
            }
        }

        while (rows.len() as u64) >= MO_LIMIT_FAILURE_RECORDS
            || total + need_bytes > MO_LIMIT_FAILURE_STORE_BYTES as usize
        {
            if let Some(pos) = rows.iter().position(|r| !r.first) {
                let removed = rows.remove(pos);
                total = total.saturating_sub(removed.bytes);
                drop_ids.push(removed.id);
            } else if !rows.is_empty() {
                let drop_kind = rows[0].kind.clone();
                let mut i = 0usize;
                let mut dropped_any = false;
                while i < rows.len() {
                    if rows[i].kind == drop_kind {
                        let removed = rows.remove(i);
                        total = total.saturating_sub(removed.bytes);
                        drop_ids.push(removed.id);
                        dropped_any = true;
                    } else {
                        i += 1;
                    }
                }
                if dropped_any {
                    evicted_kinds_delta += 1;
                }
            } else {
                return self.rollback_capture(CaptureStatus::Refused);
            }
        }

        for id in drop_ids {
            if self
                .conn
                .execute("DELETE FROM failure WHERE id=?1", params![id as i64])
                .is_err()
                || self
                    .conn
                    .execute("DELETE FROM failure_state WHERE id=?1", params![id as i64])
                    .is_err()
            {
                return self.rollback_capture(CaptureStatus::Refused);
            }
        }

        if self
            .conn
            .execute(
                "INSERT INTO failure(id,kind,first,message) VALUES(?1,?2,?3,?4)",
                params![
                    next_id as i64,
                    kind,
                    i64::from(is_first),
                    msg_frame.as_slice()
                ],
            )
            .is_err()
            || self
                .conn
                .execute(
                    "INSERT INTO failure_state(id,record) VALUES(?1,?2)",
                    params![next_id as i64, state_frame.as_slice()],
                )
                .is_err()
        {
            return self.rollback_capture(CaptureStatus::Refused);
        }

        if self.conn.execute_batch("COMMIT").is_err() {
            let _ = self.conn.execute_batch("ROLLBACK");
            self.mark_unsafe();
            return CaptureStatus::Unsafe;
        }
        self.evicted_kinds = self.evicted_kinds.saturating_add(evicted_kinds_delta);
        CaptureStatus::Ok(next_id)
    }

    fn rollback_capture(&mut self, fallback: CaptureStatus) -> CaptureStatus {
        if !self.conn.is_autocommit() && self.conn.execute_batch("ROLLBACK").is_err() {
            self.mark_unsafe();
            return CaptureStatus::Unsafe;
        }
        if self.current_head().is_err() {
            self.mark_unsafe();
            return CaptureStatus::Unsafe;
        }
        fallback
    }

    pub fn failure_catalog(&self, after: u64) -> Result<(Vec<StoredFailure>, u32), StoreStatus> {
        if self.is_unsafe {
            return Err(StoreStatus::Io);
        }
        match self.check_failure_pairs_complete() {
            PairCheck::Ok => {}
            PairCheck::Damaged => return Err(StoreStatus::Corrupt),
            PairCheck::Io => return Err(StoreStatus::Io),
        }
        let limit = MO_LIMIT_FAILURE_VIEW_RECORDS as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT f.id,f.kind,f.first,f.message,length(s.record) \
                 FROM failure f JOIN failure_state s ON f.id=s.id \
                 WHERE f.id>?1 ORDER BY f.id LIMIT ?2",
            )
            .map_err(|e| map_sqlite_error(&e))?;
        let mut rows = stmt
            .query(params![after as i64, limit])
            .map_err(|e| map_sqlite_error(&e))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| map_sqlite_error(&e))? {
            let id: i64 = row.get(0).map_err(|_| StoreStatus::Corrupt)?;
            let kind: String = row.get(1).map_err(|_| StoreStatus::Corrupt)?;
            let first: i64 = row.get(2).map_err(|_| StoreStatus::Corrupt)?;
            let msg_blob: Vec<u8> = row.get(3).map_err(|_| StoreStatus::Corrupt)?;
            let state_len: i64 = row.get(4).map_err(|_| StoreStatus::Corrupt)?;
            if id <= 0 || !kind_valid(&kind) || (first != 0 && first != 1) || state_len < 0 {
                return Err(StoreStatus::Corrupt);
            }
            let message = decode_frame(StoreRecordKind::FailureMessage, &msg_blob)
                .ok_or(StoreStatus::Corrupt)?;
            let parsed = read_failure_record(&message.bytes).ok_or(StoreStatus::Corrupt)?;
            if parsed.id != id as u64 {
                return Err(StoreStatus::Corrupt);
            }
            out.push(StoredFailure {
                id: id as u64,
                kind,
                first: first != 0,
                state: StoreRecord {
                    kind: StoreRecordKind::FailureState,
                    sequence: message.sequence,
                    image: message.image,
                    bytes: Vec::new(),
                },
                state_bytes: (state_len as usize).saturating_sub(STORE_FRAME_BYTES),
                message,
            });
        }
        let total_after: i64 = self
            .conn
            .query_row(
                "SELECT count(*) FROM failure WHERE id>?1",
                params![after as i64],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error(&e))?;
        let omitted = (total_after.max(0) as u64).saturating_sub(out.len() as u64) as u32;
        Ok((out, omitted))
    }

    pub fn failure_get(&self, id: u64) -> Result<Option<StoredFailure>, StoreStatus> {
        if self.is_unsafe {
            return Err(StoreStatus::Io);
        }
        if id == 0 || id > i64::MAX as u64 {
            return Ok(None);
        }
        match self.check_failure_pairs_complete() {
            PairCheck::Ok => {}
            PairCheck::Damaged => return Err(StoreStatus::Corrupt),
            PairCheck::Io => return Err(StoreStatus::Io),
        }
        let row: Option<(String, i64, Vec<u8>, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT f.kind,f.first,f.message,s.record \
                 FROM failure f JOIN failure_state s ON f.id=s.id WHERE f.id=?1",
                params![id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| map_sqlite_error(&e))?;
        let Some((kind, first, msg_blob, state_blob)) = row else {
            return Ok(None);
        };
        if !kind_valid(&kind) || (first != 0 && first != 1) {
            return Err(StoreStatus::Corrupt);
        }
        let state =
            decode_frame(StoreRecordKind::FailureState, &state_blob).ok_or(StoreStatus::Corrupt)?;
        let message =
            decode_frame(StoreRecordKind::FailureMessage, &msg_blob).ok_or(StoreStatus::Corrupt)?;
        if state.sequence != message.sequence || state.image != message.image {
            return Err(StoreStatus::Corrupt);
        }
        let parsed = read_failure_record(&message.bytes).ok_or(StoreStatus::Corrupt)?;
        if parsed.id != id {
            return Err(StoreStatus::Corrupt);
        }
        let state_bytes = state.bytes.len();
        Ok(Some(StoredFailure {
            id,
            kind,
            first: first != 0,
            state,
            state_bytes,
            message,
        }))
    }

    pub fn failure_stats(&self) -> Result<(u32, u64), StoreStatus> {
        if self.is_unsafe {
            return Err(StoreStatus::Io);
        }
        match self.check_failure_pairs_complete() {
            PairCheck::Ok => {}
            PairCheck::Damaged => return Err(StoreStatus::Corrupt),
            PairCheck::Io => return Err(StoreStatus::Io),
        }
        let count: i64 = self
            .conn
            .query_row("SELECT count(*) FROM failure", [], |r| r.get(0))
            .map_err(|e| map_sqlite_error(&e))?;
        if count < 0 || count as u64 > MO_LIMIT_FAILURE_RECORDS {
            return Err(StoreStatus::Corrupt);
        }
        Ok((count as u32, self.evicted_kinds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary::failure::{FailureContextStatus, FailureRecord, write_failure_record};

    #[test]
    fn failure_capture_catalog_get_stats_and_refusals_work() {
        let dir = std::env::temp_dir().join(format!(
            "mo-store-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db = dir.join("fail.sqlite");
        let mut store = ServiceStore::open(Some(&db)).expect("open");

        let bad_state = StoreRecord {
            kind: StoreRecordKind::State,
            sequence: 1,
            image: 7,
            bytes: b"st".to_vec(),
        };
        let bad_msg = StoreRecord {
            kind: StoreRecordKind::FailureMessage,
            sequence: 1,
            image: 7,
            bytes: vec![0u8; 4],
        };
        assert_eq!(
            store.capture_failure("stop", &bad_state, &bad_msg),
            CaptureStatus::Refused
        );
        assert_eq!(
            store.capture_failure("", &bad_state, &bad_msg),
            CaptureStatus::Refused
        );

        let rec = FailureRecord {
            id: 0,
            sequence: 1,
            arrival: 100,
            timer: false,
            handler: 0,
            name: "boom".to_string(),
            read_only: false,
            arguments: Vec::new(),
            signature_version: 1,
            class: 0,
            reason: "stop".to_string(),
            limit: String::new(),
            limit_value: 0,
            function: 0,
            file: 0,
            start: 0,
            end: 0,
            work: 10,
            heap: 1024,
            stack: 64,
            depth: 2,
            saved: 8,
            program: 7,
            build: [2u8; 32],
            label: "v0".to_string(),
            schema: [3u8; 32],
            context_status: FailureContextStatus::Complete,
            context: "ctx".to_string(),
        };
        let msg_bytes = write_failure_record(&rec).expect("encode failure record");
        let fs_rec = StoreRecord {
            kind: StoreRecordKind::FailureState,
            sequence: 1,
            image: 7,
            bytes: b"saved-state".to_vec(),
        };
        let fm_rec = StoreRecord {
            kind: StoreRecordKind::FailureMessage,
            sequence: 1,
            image: 7,
            bytes: msg_bytes,
        };
        assert_eq!(
            store.capture_failure("stop:boom", &fs_rec, &fm_rec),
            CaptureStatus::Ok(1)
        );
        assert_eq!(
            store.capture_failure("stop:boom", &fs_rec, &fm_rec),
            CaptureStatus::Ok(2)
        );

        let (cat, left) = store.failure_catalog(0).expect("catalog");
        assert_eq!(left, 0);
        assert_eq!(cat.len(), 2);
        assert!(cat[0].first);
        assert!(!cat[1].first);

        let got = store.failure_get(1).expect("get 1").expect("present");
        assert_eq!(got.id, 1);
        assert_eq!(got.state.bytes, b"saved-state");
        assert!(store.failure_get(99).expect("get 99").is_none());

        let (count, evicted) = store.failure_stats().expect("stats");
        assert_eq!(count, 2);
        assert_eq!(evicted, 0);

        let loaded = store.load().expect("load empty log");
        assert!(loaded.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
