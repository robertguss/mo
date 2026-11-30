//! SQLite WAL + snapshot persistence for `durable actor` instances in `mo serve`.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use mo_vm::ActorPersistence;
use rusqlite::{Connection, OptionalExtension, params};

const COMPACT_EVERY: i64 = 64;

pub struct SqliteActorPersistence {
    conn: Connection,
}

impl SqliteActorPersistence {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let db_path = data_dir.join("actors.sqlite");
        let conn = Connection::open(&db_path).map_err(|e| {
            format!(
                "could not open durable actor store {}: {e}",
                db_path.display()
            )
        })?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS actor_state (
                 name TEXT PRIMARY KEY,
                 schema BLOB NOT NULL,
                 state BLOB NOT NULL,
                 seq INTEGER NOT NULL,
                 updated_us INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS actor_wal (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 name TEXT NOT NULL,
                 tool TEXT NOT NULL,
                 state BLOB NOT NULL,
                 recorded_us INTEGER NOT NULL
             ) STRICT;",
        )
        .map_err(|e| format!("could not initialize durable actor schema: {e}"))?;
        Ok(Self { conn })
    }
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl ActorPersistence for SqliteActorPersistence {
    fn load_snapshot(
        &mut self,
        actor_name: &str,
        schema_bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT schema, state FROM actor_state WHERE name = ?1",
                params![actor_name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("query actor_state failed: {e}"))?;
        let Some((saved_schema, saved_state)) = row else {
            return Ok(None);
        };
        if saved_schema != schema_bytes {
            return Err(format!(
                "durable actor {actor_name} state schema changed since last snapshot"
            ));
        }
        Ok(Some(saved_state))
    }

    fn save_snapshot(
        &mut self,
        actor_name: &str,
        tool_name: &str,
        schema_bytes: &[u8],
        state_bytes: &[u8],
    ) -> Result<(), String> {
        let ts = now_us();
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin actor transaction failed: {e}"))?;
        tx.execute(
            "INSERT INTO actor_wal (name, tool, state, recorded_us) VALUES (?1, ?2, ?3, ?4)",
            params![actor_name, tool_name, state_bytes, ts],
        )
        .map_err(|e| format!("append actor_wal failed: {e}"))?;
        let seq = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO actor_state (name, schema, state, seq, updated_us)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET
               schema = excluded.schema,
               state = excluded.state,
               seq = excluded.seq,
               updated_us = excluded.updated_us",
            params![actor_name, schema_bytes, state_bytes, seq, ts],
        )
        .map_err(|e| format!("upsert actor_state failed: {e}"))?;
        if seq % COMPACT_EVERY == 0 {
            let _ = tx.execute(
                "DELETE FROM actor_wal WHERE name = ?1 AND seq < ?2",
                params![actor_name, seq],
            );
        }
        tx.commit()
            .map_err(|e| format!("commit actor transaction failed: {e}"))
    }
}
