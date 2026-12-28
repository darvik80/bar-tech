use crate::config::DbConfig;
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub device_id: String,
    pub locale: String,
    pub voice_id: String,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub device_id: String,
    pub role: String,
    pub content: String,
}

/// One knowledge-base document — the source of truth for everything the bar
/// knows: menu, FAQ, persona, jokes, stories, guest memory and bar events.
#[derive(Debug, Clone, Serialize)]
pub struct KbDoc {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tags: String,
    /// md file name this doc was seeded from (empty for DB/API docs).
    pub origin: String,
    /// device_id for per-device memory (`guest`, `event`); empty = global.
    pub scope: String,
    pub hash: String,
    pub updated_at: String,
}

/// Derived index row without the vector.
#[derive(Debug, Clone)]
pub struct ChunkMeta {
    pub id: i64,
    pub source: String,
    pub kind: String,
    pub content: String,
    pub hash: String,
    pub embed_model: String,
    pub scope: String,
    pub has_embedding: bool,
}

#[derive(Debug, Clone)]
pub struct StoredChunk {
    pub kind: String,
    pub content: String,
    pub scope: String,
    pub embedding: Vec<f32>,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    cfg: DbConfig,
}

impl Database {
    pub fn open(cfg: DbConfig) -> Result<Self> {
        if let Some(parent) = Path::new(&cfg.path).parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(&cfg.path).context("open sqlite")?;
        // The pre-SQLite-knowledge index had (id, source, content, embedding);
        // it is derived data, so the old shape is dropped and rebuilt.
        let has_doc_id: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(rag_chunk)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            let found = cols
                .filter_map(std::result::Result::ok)
                .any(|c| c == "doc_id");
            found
        };
        if !has_doc_id {
            conn.execute_batch("DROP TABLE IF EXISTS rag_chunk;")?;
        }
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS device (
                device_id TEXT PRIMARY KEY,
                locale TEXT NOT NULL DEFAULT 'ru',
                voice_id TEXT NOT NULL DEFAULT 'default',
                last_active_at TEXT
            );
            CREATE TABLE IF NOT EXISTS message (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                device_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_message_device ON message(device_id, created_at);
            CREATE TABLE IF NOT EXISTS kb_doc (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                body TEXT NOT NULL,
                tags TEXT NOT NULL DEFAULT '',
                origin TEXT NOT NULL DEFAULT '',
                scope TEXT NOT NULL DEFAULT '',
                hash TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS rag_chunk (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                doc_id INTEGER NOT NULL,
                source TEXT NOT NULL,
                kind TEXT NOT NULL,
                content TEXT NOT NULL,
                hash TEXT NOT NULL,
                embed_model TEXT NOT NULL,
                embedding BLOB,
                scope TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_rag_chunk_doc ON rag_chunk(doc_id);
            CREATE TABLE IF NOT EXISTS told (
                device_id TEXT NOT NULL,
                chunk_id INTEGER NOT NULL,
                told_at TEXT NOT NULL,
                PRIMARY KEY (device_id, chunk_id)
            );
            "#,
        )?;
        info!(path = %cfg.path, "sqlite ready");
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            cfg,
        })
    }

    pub fn get_or_create_device(&self, device_id: &str) -> Result<Device> {
        let conn = self.conn.lock().unwrap();
        let existing = conn.query_row(
            "SELECT device_id, locale, voice_id FROM device WHERE device_id=?1",
            params![device_id],
            |r| {
                Ok(Device {
                    device_id: r.get(0)?,
                    locale: r.get(1)?,
                    voice_id: r.get(2)?,
                })
            },
        );
        if let Ok(d) = existing {
            return Ok(d);
        }
        conn.execute(
            "INSERT INTO device(device_id, locale, voice_id, last_active_at) VALUES(?1,'ru','default',?2)",
            params![device_id, Utc::now().to_rfc3339()],
        )?;
        Ok(Device {
            device_id: device_id.to_string(),
            locale: "ru".into(),
            voice_id: "default".into(),
        })
    }

    pub fn list_devices(&self) -> Result<Vec<Device>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT device_id, locale, voice_id FROM device")?;
        let rows = stmt.query_map([], |r| {
            Ok(Device {
                device_id: r.get(0)?,
                locale: r.get(1)?,
                voice_id: r.get(2)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn add_message(&self, msg: &Message) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO message(device_id, role, content, created_at) VALUES(?1,?2,?3,?4)",
            params![
                msg.device_id,
                msg.role,
                msg.content,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn get_messages(&self, device_id: &str, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT device_id, role, content FROM message WHERE device_id=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![device_id, limit as i64], |r| {
            Ok(Message {
                device_id: r.get(0)?,
                role: r.get(1)?,
                content: r.get(2)?,
            })
        })?;
        let mut msgs: Vec<_> = rows.filter_map(|r| r.ok()).collect();
        msgs.reverse();
        Ok(msgs)
    }

    pub fn list_docs(&self) -> Result<Vec<KbDoc>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, kind, title, body, tags, origin, scope, hash, updated_at FROM kb_doc ORDER BY id",
        )?;
        let rows = stmt.query_map([], row_to_doc)?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn docs_by_kind(&self, kind: &str) -> Result<Vec<KbDoc>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, kind, title, body, tags, origin, scope, hash, updated_at FROM kb_doc WHERE kind=?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![kind], row_to_doc)?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn doc_by_origin(&self, origin: &str) -> Result<Option<KbDoc>> {
        let conn = self.conn.lock().unwrap();
        let doc = conn
            .query_row(
                "SELECT id, kind, title, body, tags, origin, scope, hash, updated_at FROM kb_doc WHERE origin=?1 ORDER BY id LIMIT 1",
                params![origin],
                row_to_doc,
            )
            .optional()?;
        Ok(doc)
    }

    pub fn doc_by_id(&self, id: i64) -> Result<Option<KbDoc>> {
        let conn = self.conn.lock().unwrap();
        let doc = conn
            .query_row(
                "SELECT id, kind, title, body, tags, origin, scope, hash, updated_at FROM kb_doc WHERE id=?1",
                params![id],
                row_to_doc,
            )
            .optional()?;
        Ok(doc)
    }

    pub fn set_chunk_source(&self, id: i64, source: &str, scope: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE rag_chunk SET source=?1, scope=?2 WHERE id=?3",
            params![source, scope, id],
        )?;
        Ok(())
    }

    pub fn insert_doc(
        &self,
        kind: &str,
        title: &str,
        body: &str,
        tags: &str,
        origin: &str,
        scope: &str,
        hash: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kb_doc(kind, title, body, tags, origin, scope, hash, updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                kind,
                title,
                body,
                tags,
                origin,
                scope,
                hash,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Update a doc edited through the API: same kind+title+scope, new body.
    pub fn upsert_doc(
        &self,
        kind: &str,
        title: &str,
        body: &str,
        tags: &str,
        scope: &str,
        hash: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM kb_doc WHERE kind=?1 AND title=?2 AND scope=?3 AND origin='' ORDER BY id LIMIT 1",
                params![kind, title, scope],
                |r| r.get(0),
            )
            .optional()?;
        match existing {
            Some(id) => {
                conn.execute(
                    "UPDATE kb_doc SET body=?1, tags=?2, hash=?3, updated_at=?4 WHERE id=?5",
                    params![body, tags, hash, Utc::now().to_rfc3339(), id],
                )?;
                Ok(id)
            }
            None => {
                conn.execute(
                    "INSERT INTO kb_doc(kind, title, body, tags, origin, scope, hash, updated_at) VALUES(?1,?2,?3,?4,'',?5,?6,?7)",
                    params![
                        kind,
                        title,
                        body,
                        tags,
                        scope,
                        hash,
                        Utc::now().to_rfc3339()
                    ],
                )?;
                Ok(conn.last_insert_rowid())
            }
        }
    }

    pub fn chunks_for_doc(&self, doc_id: i64) -> Result<Vec<ChunkMeta>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, source, kind, content, hash, embed_model, scope, embedding IS NOT NULL FROM rag_chunk WHERE doc_id=?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![doc_id], row_to_chunk_meta)?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn insert_chunk(
        &self,
        doc_id: i64,
        source: &str,
        kind: &str,
        content: &str,
        hash: &str,
        embed_model: &str,
        scope: &str,
        embedding: Option<&[f32]>,
    ) -> Result<i64> {
        let blob = embedding.map(f32_slice_to_bytes);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO rag_chunk(doc_id, source, kind, content, hash, embed_model, embedding, scope) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![doc_id, source, kind, content, hash, embed_model, blob, scope],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn set_chunk_embedding(&self, id: i64, embed_model: &str, embedding: &[f32]) -> Result<()> {
        let blob = f32_slice_to_bytes(embedding);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE rag_chunk SET embed_model=?1, embedding=?2 WHERE id=?3",
            params![embed_model, blob, id],
        )?;
        Ok(())
    }

    pub fn delete_chunk(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM told WHERE chunk_id=?1", params![id])?;
        conn.execute("DELETE FROM rag_chunk WHERE id=?1", params![id])?;
        Ok(())
    }

    /// Every embedded chunk of one embedding model — mixing vectors of two
    /// models in one cosine pass would compare unrelated spaces.
    pub fn stored_chunks(&self, embed_model: &str) -> Result<Vec<StoredChunk>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT kind, content, scope, embedding FROM rag_chunk WHERE embed_model=?1 AND embedding IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![embed_model], |r| {
            let blob: Vec<u8> = r.get(3)?;
            Ok(StoredChunk {
                kind: r.get(0)?,
                content: r.get(1)?,
                scope: r.get(2)?,
                embedding: bytes_to_f32_vec(&blob),
            })
        })?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    /// Chunks of the given kinds visible to a device; vectors are not needed
    /// to rotate a joke into the prompt, so NULL embeddings stay eligible.
    pub fn chunks_for_rotation(&self, kinds: &[&str], device_id: &str) -> Result<Vec<ChunkMeta>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (0..kinds.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, source, kind, content, hash, embed_model, scope, embedding IS NOT NULL FROM rag_chunk WHERE kind IN ({placeholders}) AND (scope='' OR scope=?{}) ORDER BY id",
            kinds.len() + 1
        );
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&sql)?;
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for k in kinds {
            args.push(Box::new(k.to_string()));
        }
        args.push(Box::new(device_id.to_string()));
        let refs: Vec<&dyn rusqlite::types::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), row_to_chunk_meta)?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn told_map(&self, device_id: &str) -> Result<HashMap<i64, String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT chunk_id, told_at FROM told WHERE device_id=?1")?;
        let rows = stmt.query_map(params![device_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn mark_told(&self, device_id: &str, chunk_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO told(device_id, chunk_id, told_at) VALUES(?1,?2,?3) ON CONFLICT(device_id, chunk_id) DO UPDATE SET told_at=excluded.told_at",
            params![device_id, chunk_id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Keep only the newest `keep` guest docs of a device.
    pub fn prune_guest_docs(&self, device_id: &str, keep: usize) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM told WHERE chunk_id IN (SELECT id FROM rag_chunk WHERE doc_id IN (SELECT id FROM kb_doc WHERE kind='guest' AND scope=?1 AND id NOT IN (SELECT id FROM kb_doc WHERE kind='guest' AND scope=?1 ORDER BY id DESC LIMIT ?2)))",
            params![device_id, keep as i64],
        )?;
        conn.execute(
            "DELETE FROM rag_chunk WHERE doc_id IN (SELECT id FROM kb_doc WHERE kind='guest' AND scope=?1 AND id NOT IN (SELECT id FROM kb_doc WHERE kind='guest' AND scope=?1 ORDER BY id DESC LIMIT ?2))",
            params![device_id, keep as i64],
        )?;
        conn.execute(
            "DELETE FROM kb_doc WHERE kind='guest' AND scope=?1 AND id NOT IN (SELECT id FROM kb_doc WHERE kind='guest' AND scope=?1 ORDER BY id DESC LIMIT ?2)",
            params![device_id, keep as i64],
        )?;
        Ok(())
    }

    pub fn purge_old(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let cutoff = Utc::now() - chrono::Duration::days(self.cfg.retention_days as i64);
        let cutoff = cutoff.to_rfc3339();
        conn.execute("DELETE FROM message WHERE created_at < ?1", params![cutoff])?;
        // Guest lines and bar events are conversation memory too; the curated
        // knowledge (menu, persona, jokes) is never aged out.
        conn.execute(
            "DELETE FROM rag_chunk WHERE doc_id IN (SELECT id FROM kb_doc WHERE kind IN ('guest','event') AND updated_at < ?1)",
            params![cutoff],
        )?;
        conn.execute(
            "DELETE FROM kb_doc WHERE kind IN ('guest','event') AND updated_at < ?1",
            params![cutoff],
        )?;
        conn.execute(
            "DELETE FROM told WHERE chunk_id NOT IN (SELECT id FROM rag_chunk)",
            [],
        )?;
        Ok(())
    }

    pub fn max_turns(&self) -> usize {
        self.cfg.max_turns
    }
}

fn row_to_doc(r: &rusqlite::Row<'_>) -> rusqlite::Result<KbDoc> {
    Ok(KbDoc {
        id: r.get(0)?,
        kind: r.get(1)?,
        title: r.get(2)?,
        body: r.get(3)?,
        tags: r.get(4)?,
        origin: r.get(5)?,
        scope: r.get(6)?,
        hash: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn row_to_chunk_meta(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChunkMeta> {
    Ok(ChunkMeta {
        id: r.get(0)?,
        source: r.get(1)?,
        kind: r.get(2)?,
        content: r.get(3)?,
        hash: r.get(4)?,
        embed_model: r.get(5)?,
        scope: r.get(6)?,
        has_embedding: r.get(7)?,
    })
}

fn f32_slice_to_bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

fn bytes_to_f32_vec(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DbConfig {
            path: dir.path().join("test.db").to_string_lossy().to_string(),
            max_turns: 10,
            retention_days: 7,
        };
        (Database::open(cfg).unwrap(), dir)
    }

    #[test]
    fn legacy_rag_chunk_is_dropped_and_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE rag_chunk (id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT NOT NULL, content TEXT NOT NULL, embedding BLOB NOT NULL);
                 INSERT INTO rag_chunk(source, content, embedding) VALUES('menu.md','x', x'00000000');",
            )
            .unwrap();
        }
        let db = Database::open(DbConfig {
            path: path.to_string_lossy().to_string(),
            max_turns: 10,
            retention_days: 7,
        })
        .unwrap();
        assert!(db.stored_chunks("any").unwrap().is_empty());
        // The new shape accepts a chunk without a vector.
        let id = db
            .insert_doc("menu", "Меню", "Лагер", "", "", "", "h1")
            .unwrap();
        db.insert_chunk(id, "Меню", "menu", "Лагер", "h2", "m", "", None)
            .unwrap();
        assert_eq!(db.chunks_for_doc(id).unwrap().len(), 1);
    }

    #[test]
    fn upsert_updates_the_same_doc_and_inserts_a_new_one() {
        let (db, _dir) = temp_db();
        let a = db
            .upsert_doc("joke", "Шутка 1", "первая версия", "", "", "h1")
            .unwrap();
        let b = db
            .upsert_doc("joke", "Шутка 1", "вторая версия", "tag", "", "h2")
            .unwrap();
        assert_eq!(a, b);
        assert_eq!(db.list_docs().unwrap()[0].body, "вторая версия");
        let c = db
            .upsert_doc("joke", "Шутка 2", "другая", "", "", "h3")
            .unwrap();
        assert_ne!(a, c);
        assert_eq!(db.list_docs().unwrap().len(), 2);
    }

    #[test]
    fn told_map_tracks_what_was_already_told() {
        let (db, _dir) = temp_db();
        db.mark_told("dev", 7).unwrap();
        db.mark_told("dev", 7).unwrap();
        let map = db.told_map("dev").unwrap();
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&7));
        assert!(db.told_map("other").unwrap().is_empty());
    }
}
