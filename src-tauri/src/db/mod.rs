pub mod chats;
pub mod memory;
pub mod settings;

use crate::error::AppError;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSnapshot {
    pub id: String,
    pub chat_id: String,
    pub message_id: Option<String>,
    pub file_path: String,
    pub before_blob: Option<Vec<u8>>,
    pub after_blob: Option<Vec<u8>>,
    pub existed_before: bool,
    pub added_lines: i64,
    pub removed_lines: i64,
    pub created_at: String,
}

impl FileSnapshot {
    fn verify_rollback(&self) -> Result<(), AppError> {
        let expected = self.after_blob.as_deref()
            .ok_or_else(|| AppError::InvalidState("Snapshot has no verification data".into()))?;
        let path = Path::new(&self.file_path);
        if std::fs::metadata(path)?.len() != expected.len() as u64 || std::fs::read(path)? != expected {
            return Err(AppError::InvalidState(format!("File changed since edit: {}", self.file_path)));
        }
        Ok(())
    }

    fn restore_original(&self) -> Result<(), AppError> {
        self.verify_rollback()?;
        let path = Path::new(&self.file_path);
        if self.existed_before {
            let data = self.before_blob.as_deref()
                .ok_or_else(|| AppError::InvalidState("Snapshot has no original data".into()))?;
            atomic_write(path, data)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    fn reapply(&self) -> Result<(), AppError> {
        let path = Path::new(&self.file_path);
        let data = self.after_blob.as_deref()
            .ok_or_else(|| AppError::InvalidState("Missing recovery data".into()))?;
        if !self.existed_before {
            // Never overwrite another process's newly created file.
            use std::io::Write;
            let mut file = std::fs::File::create_new(path)?;
            file.write_all(data)?;
            file.sync_all()?;
            return Ok(());
        }
        if Some(std::fs::read(path)?.as_slice()) != self.before_blob.as_deref() {
            return Err(AppError::InvalidState("File changed during rollback".into()));
        }
        atomic_write(path, data)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    pub seq: i64,
    pub session_id: String,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointRecord {
    pub id: String,
    pub chat_id: String,
    pub turn_seq: i64,
    pub kind: String,
    pub message_seq: i64,
    pub manifest_json: String,
    pub created_at: String,
}

struct EventWriteItem {
    session_id: String,
    kind: String,
    payload: String,
    created_at: String,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    event_tx: std::sync::mpsc::SyncSender<EventWriteItem>,
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_name = format!(".tmp.{}", uuid::Uuid::new_v4());
    let temp_path = match path.parent() {
        Some(parent) => parent.join(temp_name),
        None => PathBuf::from(temp_name),
    };
    use std::io::Write;
    let mut file = std::fs::File::create_new(&temp_path)?;
    let written = file.write_all(data).and_then(|_| file.sync_all());
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err.into());
    }
    Ok(())
}

impl Database {
    pub fn new(db_path: &Path) -> Result<Self, AppError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS providers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                provider_type TEXT NOT NULL,
                base_url TEXT NOT NULL,
                api_key_name TEXT NOT NULL,
                is_active INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS models (
                id TEXT PRIMARY KEY,
                provider_id TEXT NOT NULL,
                model_name TEXT NOT NULL,
                display_name TEXT NOT NULL,
                context_window INTEGER NOT NULL DEFAULT 128000,
                max_output_tokens INTEGER NOT NULL DEFAULT 8192,
                supports_reasoning INTEGER NOT NULL DEFAULT 0,
                supports_vision INTEGER NOT NULL DEFAULT 0,
                supports_tools INTEGER NOT NULL DEFAULT 1,
                input_price_per_m REAL NOT NULL DEFAULT 0.0,
                output_price_per_m REAL NOT NULL DEFAULT 0.0,
                is_active INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                FOREIGN KEY (provider_id) REFERENCES providers (id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                root_path TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chats (
                id TEXT PRIMARY KEY,
                project_id TEXT,
                title TEXT NOT NULL,
                model_id TEXT NOT NULL,
                system_prompt TEXT NOT NULL,
                is_pinned INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (project_id) REFERENCES projects (id) ON DELETE SET NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                model_id TEXT,
                reasoning_content TEXT,
                tool_calls TEXT,
                tool_call_id TEXT,
                sequence_num INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (chat_id) REFERENCES chats (id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS file_snapshots (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                message_id TEXT,
                file_path TEXT NOT NULL,
                before_blob BLOB,
                after_blob BLOB,
                existed_before INTEGER NOT NULL,
                added_lines INTEGER NOT NULL DEFAULT 0,
                removed_lines INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                FOREIGN KEY (chat_id) REFERENCES chats (id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS chat_context_cache (
                chat_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                messages_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS agent_checkpoints (
                chat_id TEXT PRIMARY KEY,
                history_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS goal_states (
                chat_id TEXT PRIMARY KEY,
                state_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS memory_entries (
                id TEXT PRIMARY KEY,
                category TEXT NOT NULL,
                key TEXT NOT NULL,
                content TEXT NOT NULL,
                token_count INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mcp_servers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                transport_type TEXT NOT NULL,
                command TEXT,
                args TEXT,
                env TEXT,
                url TEXT,
                is_enabled INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS scheduled_jobs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cron_expression TEXT NOT NULL,
                prompt TEXT NOT NULL,
                model_id TEXT NOT NULL,
                chat_id TEXT,
                is_active INTEGER NOT NULL DEFAULT 1,
                last_run_at TEXT,
                next_run_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS model_usage_stats (
                id TEXT PRIMARY KEY,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                chat_id TEXT NOT NULL,
                prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0,
                total_tokens INTEGER NOT NULL DEFAULT 0,
                estimated_cost REAL NOT NULL DEFAULT 0.0,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_messages_chat_seq ON messages (chat_id, sequence_num);
            CREATE INDEX IF NOT EXISTS idx_snapshots_chat_path ON file_snapshots (chat_id, file_path);
            CREATE INDEX IF NOT EXISTS idx_memory_cat_key ON memory_entries (category, key);
            CREATE TABLE IF NOT EXISTS plan_states (
                chat_id TEXT PRIMARY KEY,
                plan_mode INTEGER NOT NULL DEFAULT 0,
                plan_markdown TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS token_cache (
                hash TEXT PRIMARY KEY,
                tokens INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_memory (
                chat_id TEXT PRIMARY KEY,
                memory_markdown TEXT NOT NULL,
                last_msg_count INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_artifacts (
                chat_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                value TEXT NOT NULL,
                touched_at TEXT NOT NULL,
                PRIMARY KEY (chat_id, kind, value)
            );

            CREATE TABLE IF NOT EXISTS compaction_events (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                tier TEXT NOT NULL,
                tokens_before INTEGER NOT NULL,
                tokens_after INTEGER NOT NULL,
                details TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_usage_provider_model ON model_usage_stats (provider_id, model_id);
            CREATE INDEX IF NOT EXISTS idx_artifacts_chat_kind ON session_artifacts (chat_id, kind, touched_at DESC);
            CREATE TABLE IF NOT EXISTS checkpoints (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                turn_seq INTEGER NOT NULL DEFAULT 0,
                kind TEXT NOT NULL,
                message_seq INTEGER NOT NULL DEFAULT 0,
                manifest_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                payload TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_compaction_chat ON compaction_events (chat_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_checkpoints_chat ON checkpoints (chat_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events (session_id, seq);",
        )?;

        let _ = conn.execute("ALTER TABLE messages ADD COLUMN model_id TEXT", []);

        let (event_tx, event_rx) = std::sync::mpsc::sync_channel::<EventWriteItem>(2048);
        let writer_db_path = db_path.to_path_buf();
        std::thread::spawn(move || {
            if let Ok(wconn) = Connection::open(&writer_db_path) {
                let _ = wconn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;");
                while let Ok(item) = event_rx.recv() {
                    let _ = wconn.execute(
                        "INSERT INTO events (session_id, kind, payload, created_at) VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![item.session_id, item.kind, item.payload, item.created_at],
                    );
                }
            }
        });

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            event_tx,
        })
    }

    pub fn conn(&self) -> Arc<Mutex<Connection>> {
        self.conn.clone()
    }

    pub fn record_file_snapshot(&self, snapshot: &FileSnapshot) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO file_snapshots (id, chat_id, message_id, file_path, before_blob, after_blob, existed_before, added_lines, removed_lines, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                snapshot.id,
                snapshot.chat_id,
                snapshot.message_id,
                snapshot.file_path,
                snapshot.before_blob,
                snapshot.after_blob,
                if snapshot.existed_before { 1 } else { 0 },
                snapshot.added_lines,
                snapshot.removed_lines,
                snapshot.created_at
            ],
        )?;
        Ok(())
    }

    pub fn get_file_snapshot(&self, snapshot_id: &str) -> Result<FileSnapshot, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, message_id, file_path, before_blob, after_blob, existed_before, added_lines, removed_lines, created_at
             FROM file_snapshots WHERE id = ?1",
        )?;
        let snapshot = stmt.query_row([snapshot_id], |row| {
            let existed: i64 = row.get(6)?;
            Ok(FileSnapshot {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                message_id: row.get(2)?,
                file_path: row.get(3)?,
                before_blob: row.get(4)?,
                after_blob: row.get(5)?,
                existed_before: existed != 0,
                added_lines: row.get(7)?,
                removed_lines: row.get(8)?,
                created_at: row.get(9)?,
            })
        })?;
        Ok(snapshot)
    }

    pub fn list_snapshots_for_chat(&self, chat_id: &str) -> Result<Vec<FileSnapshot>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, message_id, file_path, before_blob, after_blob, existed_before, added_lines, removed_lines, created_at
             FROM file_snapshots WHERE chat_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([chat_id], |row| {
            let existed: i64 = row.get(6)?;
            Ok(FileSnapshot {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                message_id: row.get(2)?,
                file_path: row.get(3)?,
                before_blob: row.get(4)?,
                after_blob: row.get(5)?,
                existed_before: existed != 0,
                added_lines: row.get(7)?,
                removed_lines: row.get(8)?,
                created_at: row.get(9)?,
            })
        })?;
        let mut result = Vec::new();
        for item in rows {
            result.push(item?);
        }
        Ok(result)
    }

    /// Fold chronological snapshots into the original and final contents of
    /// each file. Undo also requires an uninterrupted chain within this chat.
    pub fn fold_file_snapshots(
        &self,
        ids: &[String],
        undo_chat: Option<&str>,
    ) -> Result<Vec<FileSnapshot>, AppError> {
        let mut positions = std::collections::HashMap::new();
        let mut files: Vec<FileSnapshot> = Vec::new();
        for id in ids {
            let next = self.get_file_snapshot(id)?;
            if let Some(chat) = undo_chat {
                if next.chat_id != chat || next.after_blob.is_none()
                    || (next.existed_before && next.before_blob.is_none())
                {
                    return Err(AppError::InvalidState(format!("Incomplete or unrelated snapshot: {id}")));
                }
            }
            let key = crate::tools::path_norm::path_key(Path::new(&next.file_path));
            let index = *positions.entry(key).or_insert(files.len());
            if let Some(file) = files.get_mut(index) {
                if undo_chat.is_some() && (!next.existed_before || file.after_blob != next.before_blob) {
                    return Err(AppError::InvalidState(format!(
                        "Changes outside the selected edits: {}", next.file_path
                    )));
                }
                file.after_blob = next.after_blob;
            } else {
                files.push(next);
            }
        }
        Ok(files)
    }

    pub fn rollback_file_snapshots(&self, chat: &str, ids: &[String]) -> Result<(), AppError> {
        let files = self.fold_file_snapshots(ids, Some(chat))?;
        for file in &files {
            file.verify_rollback()?;
        }
        for (index, file) in files.iter().enumerate() {
            if let Err(err) = file.restore_original() {
                let mut failures = Vec::new();
                for previous in files[..index].iter().rev() {
                    if let Err(cause) = previous.reapply() {
                        failures.push(format!("{} ({cause})", previous.file_path));
                    }
                }
                if failures.is_empty() {
                    return Err(err);
                }
                return Err(AppError::InvalidState(format!(
                    "{err}. Review files that could not be returned to their previous state: {}",
                    failures.join(", ")
                )));
            }
        }
        Ok(())
    }

    pub fn rollback_file_snapshot(&self, snapshot_id: &str) -> Result<FileSnapshot, AppError> {
        let snapshot = self.get_file_snapshot(snapshot_id)?;
        snapshot.restore_original()?;
        Ok(snapshot)
    }

    pub fn save_goal_state(&self, chat_id: &str, state_json: &str) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO goal_states (chat_id, state_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(chat_id) DO UPDATE SET state_json = excluded.state_json, updated_at = excluded.updated_at",
            rusqlite::params![chat_id, state_json, now],
        )?;
        Ok(())
    }

    pub fn load_goal_state(&self, chat_id: &str) -> Result<Option<String>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare("SELECT state_json FROM goal_states WHERE chat_id = ?1")?;
        let mut rows = stmt.query([chat_id])?;
        if let Some(row) = rows.next()? {
            let s: String = row.get(0)?;
            Ok(Some(s))
        } else {
            Ok(None)
        }
    }

    pub fn delete_goal_state(&self, chat_id: &str) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        conn.execute("DELETE FROM goal_states WHERE chat_id = ?1", [chat_id])?;
        Ok(())
    }

    pub fn save_plan_state(&self, chat_id: &str, plan_mode: bool, plan_markdown: &str) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO plan_states (chat_id, plan_mode, plan_markdown, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat_id) DO UPDATE SET plan_mode = excluded.plan_mode, plan_markdown = excluded.plan_markdown, updated_at = excluded.updated_at",
            rusqlite::params![chat_id, if plan_mode { 1 } else { 0 }, plan_markdown, now],
        )?;
        Ok(())
    }

    pub fn load_plan_state(&self, chat_id: &str) -> Result<Option<(bool, String)>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare("SELECT plan_mode, plan_markdown FROM plan_states WHERE chat_id = ?1")?;
        let mut rows = stmt.query([chat_id])?;
        if let Some(row) = rows.next()? {
            let pm: i64 = row.get(0)?;
            let md: String = row.get(1)?;
            Ok(Some((pm != 0, md)))
        } else {
            Ok(None)
        }
    }

    pub fn delete_plan_state(&self, chat_id: &str) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        conn.execute("DELETE FROM plan_states WHERE chat_id = ?1", [chat_id])?;
        Ok(())
    }

    pub fn get_cached_token_count(&self, hash: &str) -> Result<Option<u32>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare("SELECT tokens FROM token_cache WHERE hash = ?1")?;
        let mut rows = stmt.query([hash])?;
        if let Some(row) = rows.next()? {
            let t: i64 = row.get(0)?;
            Ok(Some(t as u32))
        } else {
            Ok(None)
        }
    }

    pub fn set_cached_token_count(&self, hash: &str, tokens: u32) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO token_cache (hash, tokens, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(hash) DO UPDATE SET tokens = excluded.tokens, updated_at = excluded.updated_at",
            rusqlite::params![hash, tokens as i64, now],
        )?;
        Ok(())
    }

    pub fn save_session_memory(&self, chat_id: &str, memory_markdown: &str, last_msg_count: usize) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO session_memory (chat_id, memory_markdown, last_msg_count, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat_id) DO UPDATE SET memory_markdown = excluded.memory_markdown, last_msg_count = excluded.last_msg_count, updated_at = excluded.updated_at",
            rusqlite::params![chat_id, memory_markdown, last_msg_count as i64, now],
        )?;
        Ok(())
    }

    pub fn load_session_memory(&self, chat_id: &str) -> Result<Option<(String, usize)>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare("SELECT memory_markdown, last_msg_count FROM session_memory WHERE chat_id = ?1")?;
        let mut rows = stmt.query([chat_id])?;
        if let Some(row) = rows.next()? {
            let md: String = row.get(0)?;
            let cnt: i64 = row.get(1)?;
            Ok(Some((md, cnt as usize)))
        } else {
            Ok(None)
        }
    }

    pub fn record_session_artifact(&self, chat_id: &str, kind: &str, value: &str) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO session_artifacts (chat_id, kind, value, touched_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat_id, kind, value) DO UPDATE SET touched_at = excluded.touched_at",
            rusqlite::params![chat_id, kind, value, now],
        )?;
        Ok(())
    }

    pub fn list_recent_artifacts(&self, chat_id: &str, kind: &str, limit: usize) -> Result<Vec<String>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare(
            "SELECT value FROM session_artifacts WHERE chat_id = ?1 AND kind = ?2 ORDER BY touched_at DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(rusqlite::params![chat_id, kind, limit as i64], |row| row.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_compaction_event(
        &self,
        chat_id: &str,
        tier: &str,
        tokens_before: u32,
        tokens_after: u32,
        details: &str,
    ) -> Result<(), AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO compaction_events (id, chat_id, tier, tokens_before, tokens_after, details, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![id, chat_id, tier, tokens_before as i64, tokens_after as i64, details, now],
        )?;
        Ok(())
    }

    pub fn emit_event(&self, session_id: &str, kind: &str, payload: serde_json::Value) {
        let item = EventWriteItem {
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            payload: payload.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        let _ = self.event_tx.try_send(item);
    }

    pub fn list_events_since(&self, session_id: &str, last_seq: i64) -> Result<Vec<EventRecord>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare(
            "SELECT seq, session_id, kind, payload, created_at FROM events WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT 500",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id, last_seq], |row| {
            let p_str: String = row.get(3)?;
            let payload = serde_json::from_str(&p_str).unwrap_or(serde_json::Value::Null);
            Ok(EventRecord {
                seq: row.get(0)?,
                session_id: row.get(1)?,
                kind: row.get(2)?,
                payload,
                created_at: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn save_checkpoint_record(
        &self,
        chat_id: &str,
        checkpoint_id: &str,
        turn_seq: i64,
        kind: &str,
        message_seq: i64,
        manifest_json: &str,
        max_per_session: usize,
    ) -> Result<(), AppError> {
        let mut conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO checkpoints (id, chat_id, turn_seq, kind, message_seq, manifest_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![checkpoint_id, chat_id, turn_seq, kind, message_seq, manifest_json, now],
        )?;
        tx.execute(
            "DELETE FROM checkpoints WHERE chat_id = ?1 AND id NOT IN (SELECT id FROM checkpoints WHERE chat_id = ?1 ORDER BY created_at DESC LIMIT ?2)",
            rusqlite::params![chat_id, max_per_session as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_checkpoints(&self, chat_id: &str) -> Result<Vec<CheckpointRecord>, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_seq, kind, message_seq, manifest_json, created_at FROM checkpoints WHERE chat_id = ?1 OR chat_id LIKE ?2 ORDER BY created_at DESC LIMIT 100",
        )?;
        let pattern = format!("{}:%", chat_id);
        let rows = stmt.query_map(rusqlite::params![chat_id, pattern], |row| {
            Ok(CheckpointRecord {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                turn_seq: row.get(2)?,
                kind: row.get(3)?,
                message_seq: row.get(4)?,
                manifest_json: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_checkpoint(&self, checkpoint_id: &str) -> Result<CheckpointRecord, AppError> {
        let conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_seq, kind, message_seq, manifest_json, created_at FROM checkpoints WHERE id = ?1",
        )?;
        let rec = stmt.query_row([checkpoint_id], |row| {
            Ok(CheckpointRecord {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                turn_seq: row.get(2)?,
                kind: row.get(3)?,
                message_seq: row.get(4)?,
                manifest_json: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;
        Ok(rec)
    }

    pub fn list_all_referenced_blob_hashes(&self) -> std::collections::HashSet<String> {
        let mut set = std::collections::HashSet::new();
        let Ok(conn) = self.conn.lock() else {
            return set;
        };
        let Ok(mut stmt) = conn.prepare("SELECT manifest_json FROM checkpoints") else {
            return set;
        };
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
            for r in rows.flatten() {
                if let Ok(m) = serde_json::from_str::<crate::tools::blob_store::CheckpointManifest>(&r) {
                    for e in m.entries {
                        set.insert(e.blob_hash);
                    }
                }
            }
        }
        set
    }

    pub fn max_message_seq(&self, chat_id: &str) -> i64 {
        let Ok(conn) = self.conn.lock() else {
            return 0;
        };
        conn.query_row(
            "SELECT COALESCE(MAX(sequence_num), 0) FROM messages WHERE chat_id = ?1",
            [chat_id],
            |row| row.get(0),
        )
        .unwrap_or(0)
    }

    pub fn truncate_messages_after_seq(&self, chat_id: &str, message_seq: i64) -> Result<(), AppError> {
        let mut conn = self.conn.lock().map_err(|e| AppError::Database(e.to_string()))?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM messages WHERE chat_id = ?1 AND sequence_num > ?2",
            rusqlite::params![chat_id, message_seq],
        )?;
        tx.execute("DELETE FROM chat_context_cache WHERE chat_id = ?1", [chat_id])?;
        tx.execute(
            "DELETE FROM agent_checkpoints WHERE chat_id IN (?1, ?2)",
            rusqlite::params![format!("full_ctx:{chat_id}"), format!("tg_ctx:{chat_id}")],
        )?;
        tx.execute("DELETE FROM agent_checkpoints WHERE chat_id = ?1", [chat_id])?;
        tx.commit()?;
        Ok(())
    }
}
