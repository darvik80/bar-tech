use crate::config::RagConfig;
use crate::embed::{EmbedKind, Embedder};
use crate::storage::{ChunkMeta, Database, KbDoc};
use anyhow::{anyhow, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tracing::{info, warn};

/// Kinds that are picked fresh for variety instead of by similarity alone.
const ROTATION_KINDS: &[&str] = &["joke", "phrase", "story"];

/// Guest lines kept per device; older ones are pruned after each new one.
const GUEST_DOCS_KEEP: usize = 200;

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReindexStats {
    pub seeded: usize,
    pub docs: usize,
    pub chunks: usize,
    pub embedded: usize,
    pub reused: usize,
    pub removed: usize,
    pub failed: usize,
}

struct DocStats {
    chunks: usize,
    embedded: usize,
    reused: usize,
    removed: usize,
    failed: usize,
}

pub struct RagIndex {
    cfg: RagConfig,
    db: Database,
    /// The ONNX session takes seconds to load, so the index can be created
    /// before the model exists and gains it once the loader finishes.
    embedder: Arc<OnceCell<Arc<dyn Embedder>>>,
}

impl RagIndex {
    pub fn new(cfg: RagConfig, db: Database, embedder: Arc<dyn Embedder>) -> Self {
        Self {
            cfg,
            db,
            embedder: Arc::new(OnceCell::new_with(Some(embedder))),
        }
    }

    pub fn pending(cfg: RagConfig, db: Database) -> Self {
        Self {
            cfg,
            db,
            embedder: Arc::new(OnceCell::new()),
        }
    }

    pub fn install_embedder(&self, embedder: Arc<dyn Embedder>) -> Result<()> {
        self.embedder
            .set(embedder)
            .map_err(|_| anyhow!("embedder already installed"))
    }

    pub fn is_ready(&self) -> bool {
        self.embedder.get().is_some()
    }

    pub fn model_id(&self) -> &str {
        self.embedder
            .get()
            .map(|e| e.model_id())
            .unwrap_or_default()
    }

    /// The barista's character, rendered into the system prompt on every turn.
    pub fn persona(&self) -> String {
        self.db
            .docs_by_kind("persona")
            .map(|docs| {
                docs.into_iter()
                    .map(|d| d.body.trim().to_string())
                    .filter(|b| !b.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    }

    /// Seed the DB from `knowledge/*.md` (one-way import) and bring every
    /// chunk in sync. Unchanged chunks are neither re-embedded nor touched.
    pub async fn reindex(&self) -> Result<ReindexStats> {
        if !self.is_ready() {
            return Err(anyhow!(
                "embedding model is still loading — retry in a moment"
            ));
        }
        let seeded = self.seed_from_md().await?;
        let docs = self.db.list_docs()?;
        let mut stats = ReindexStats {
            seeded,
            docs: docs.len(),
            ..Default::default()
        };
        for doc in &docs {
            let s = self.sync_doc_chunks(doc).await?;
            stats.chunks += s.chunks;
            stats.embedded += s.embedded;
            stats.reused += s.reused;
            stats.removed += s.removed;
            stats.failed += s.failed;
        }
        info!(
            seeded = stats.seeded,
            docs = stats.docs,
            chunks = stats.chunks,
            embedded = stats.embedded,
            reused = stats.reused,
            removed = stats.removed,
            failed = stats.failed,
            model = self.model_id(),
            "rag reindexed"
        );
        Ok(stats)
    }

    /// Upsert one document from the API or the dialog and index it right away.
    pub async fn add_doc(
        &self,
        kind: &str,
        title: &str,
        body: &str,
        tags: &str,
        scope: &str,
    ) -> Result<i64> {
        let hash = doc_hash(kind, title, body);
        let id = self.db.upsert_doc(kind, title, body, tags, scope, &hash)?;
        let doc = self
            .db
            .doc_by_id(id)?
            .ok_or_else(|| anyhow!("doc {id} vanished right after upsert"))?;
        self.sync_doc_chunks(&doc).await?;
        Ok(id)
    }

    /// Remember a guest line as per-device memory.
    pub async fn remember_guest(&self, device_id: &str, text: &str) -> Result<()> {
        let title = format!("гость {}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S"));
        self.add_doc("guest", &title, text, "", device_id).await?;
        self.db.prune_guest_docs(device_id, GUEST_DOCS_KEEP)?;
        Ok(())
    }

    /// Record what actually happened on a device so the story of the bar can
    /// be retold later.
    pub async fn record_event(&self, device_id: &str, body: &str) -> Result<()> {
        let title = format!("событие {}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S"));
        self.add_doc("event", &title, body, "", device_id).await?;
        Ok(())
    }

    /// Knowledge for a chat turn: relevant chunks above the model's cut-off
    /// plus one fresh joke/phrase/story that was not told to this device yet.
    pub async fn retrieve(&self, query: &str, device_id: &str) -> Result<String> {
        let told = self.db.told_map(device_id)?;
        let mut parts: Vec<String> = Vec::new();

        if let Some(embedder) = self.embedder.get() {
            let model = embedder.model_id().to_string();
            let chunks = self.db.stored_chunks(&model)?;
            if !chunks.is_empty() {
                let q = embedder.embed(query, EmbedKind::Query).await?;
                let min_score = self
                    .cfg
                    .min_score
                    .unwrap_or_else(|| embedder.default_min_score());
                let mut scored: Vec<(f32, &crate::storage::StoredChunk)> = chunks
                    .iter()
                    .filter(|c| c.kind != "persona")
                    // Rotation kinds arrive one per turn through pick_rotation;
                    // similarity on them would dump four jokes into one answer.
                    .filter(|c| !ROTATION_KINDS.contains(&c.kind.as_str()))
                    .filter(|c| c.scope.is_empty() || c.scope == device_id)
                    .map(|c| (cosine(&q, &c.embedding), c))
                    .filter(|(s, _)| *s >= min_score)
                    .collect();
                scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                scored.truncate(self.cfg.top_k);
                for (_, c) in scored {
                    parts.push(format!("[{}] {}", c.kind, c.content));
                }
            }
        }

        if let Some(c) = self.pick_rotation(device_id, &told)? {
            parts.push(format!(
                "[{}] {} (свежее — можешь ввернуть, только если к месту)",
                c.kind, c.content
            ));
            let _ = self.db.mark_told(device_id, c.id);
        }

        Ok(parts.join("\n---\n"))
    }

    fn pick_rotation(
        &self,
        device_id: &str,
        told: &HashMap<i64, String>,
    ) -> Result<Option<ChunkMeta>> {
        let candidates = self.db.chunks_for_rotation(ROTATION_KINDS, device_id)?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let fresh: Vec<&ChunkMeta> = candidates
            .iter()
            .filter(|c| !told.contains_key(&c.id))
            .collect();
        if !fresh.is_empty() {
            let idx = rand::random::<usize>() % fresh.len();
            return Ok(Some(fresh[idx].clone()));
        }
        // Everything was told once: recycle whatever was told longest ago.
        let oldest = candidates.iter().min_by(|a, b| {
            let ta = told.get(&a.id).map(String::as_str).unwrap_or("");
            let tb = told.get(&b.id).map(String::as_str).unwrap_or("");
            ta.cmp(tb)
        });
        Ok(oldest.cloned())
    }

    async fn seed_from_md(&self) -> Result<usize> {
        let dir = Path::new(&self.cfg.knowledge_dir);
        if !dir.exists() {
            warn!(path = %dir.display(), "knowledge dir missing");
            return Ok(0);
        }
        let mut added = 0usize;
        let mut entries = tokio::fs::read_dir(dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let origin = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
            // The DB is the source of truth once a file is imported; editing
            // the md afterwards does not overwrite what lives in SQLite.
            if self.db.doc_by_origin(&origin)?.is_some() {
                continue;
            }
            let text = tokio::fs::read_to_string(&path).await?;
            if text.trim().is_empty() {
                continue;
            }
            let kind = kind_from_origin(&origin);
            let title = md_title(&text).unwrap_or_else(|| kind.to_string());
            let hash = doc_hash(kind, &title, &text);
            self.db
                .insert_doc(kind, &title, &text, "", &origin, "", &hash)?;
            info!(%origin, kind, %title, "knowledge seeded from file");
            added += 1;
        }
        Ok(added)
    }

    async fn sync_doc_chunks(&self, doc: &KbDoc) -> Result<DocStats> {
        let Some(embedder) = self.embedder.get().cloned() else {
            // Without a model the doc row is stored as is; the reindex that
            // follows model load chunks it.
            return Ok(DocStats {
                chunks: 0,
                embedded: 0,
                reused: 0,
                removed: 0,
                failed: 0,
            });
        };
        let model = embedder.model_id().to_string();
        let texts = chunk_doc(
            &doc.kind,
            &doc.title,
            &doc.body,
            self.cfg.chunk_size,
            self.cfg.chunk_overlap,
        );
        let existing = self.db.chunks_for_doc(doc.id)?;
        let mut by_hash: HashMap<String, ChunkMeta> =
            existing.into_iter().map(|c| (c.hash.clone(), c)).collect();
        let source = if doc.title.trim().is_empty() {
            doc.kind.clone()
        } else {
            doc.title.clone()
        };
        let mut wanted: HashSet<String> = HashSet::new();
        let mut stats = DocStats {
            chunks: 0,
            embedded: 0,
            reused: 0,
            removed: 0,
            failed: 0,
        };

        for content in texts {
            let hash = chunk_hash(&model, &content);
            if !wanted.insert(hash.clone()) {
                continue;
            }
            stats.chunks += 1;
            if let Some(meta) = by_hash.remove(&hash) {
                if meta.has_embedding && meta.embed_model == model {
                    if meta.source != source || meta.scope != doc.scope {
                        self.db.set_chunk_source(meta.id, &source, &doc.scope)?;
                    }
                    stats.reused += 1;
                    continue;
                }
                match embedder.embed(&content, EmbedKind::Passage).await {
                    Ok(v) => {
                        self.db.set_chunk_embedding(meta.id, &model, &v)?;
                        stats.embedded += 1;
                    }
                    Err(e) => {
                        warn!(error = %e, kind = %doc.kind, "embed failed — chunk left without a vector");
                        stats.failed += 1;
                    }
                }
                continue;
            }
            let emb = match embedder.embed(&content, EmbedKind::Passage).await {
                Ok(v) => {
                    stats.embedded += 1;
                    Some(v)
                }
                Err(e) => {
                    warn!(error = %e, kind = %doc.kind, "embed failed — chunk stored without a vector");
                    stats.failed += 1;
                    None
                }
            };
            self.db.insert_chunk(
                doc.id,
                &source,
                &doc.kind,
                &content,
                &hash,
                &model,
                &doc.scope,
                emb.as_deref(),
            )?;
        }

        for (_, stale) in by_hash {
            self.db.delete_chunk(stale.id)?;
            stats.removed += 1;
        }
        Ok(stats)
    }
}

fn kind_from_origin(origin: &str) -> &'static str {
    let stem = origin.trim_end_matches(".md").to_lowercase();
    match stem.as_str() {
        "faq" => "faq",
        "menu" => "menu",
        "persona" => "persona",
        "joke" | "jokes" => "joke",
        "story" | "stories" => "story",
        "phrase" | "phrases" => "phrase",
        _ => "fact",
    }
}

fn md_title(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.trim_start().starts_with("# "))
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .filter(|t| !t.is_empty())
}

/// Jokes and phrases are one-item-per-paragraph lists: each paragraph must
/// stay its own chunk, or a single "fresh" pick would tell five jokes at once.
/// Everything else is split at markdown headings and packed by paragraphs.
pub fn chunk_doc(kind: &str, _title: &str, body: &str, size: usize, overlap: usize) -> Vec<String> {
    let size = size.max(50);
    let overlap = overlap.min(size / 2);
    match kind {
        "joke" | "phrase" => one_per_paragraph(body, size, overlap),
        // Each FAQ bullet answers its own question; packed together they dilute
        // the matching item's vector below the noise floor of the e5 scale.
        "faq" => one_per_list_item(body, size, overlap),
        _ => section_chunks(body, size, overlap),
    }
}

fn one_per_paragraph(body: &str, size: usize, overlap: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in body.split("\n\n") {
        let p = para.trim();
        if p.is_empty() || p.starts_with('#') {
            continue;
        }
        if p.chars().count() <= size {
            out.push(p.to_string());
        } else {
            out.extend(split_chars(p, size, overlap));
        }
    }
    out
}

fn one_per_list_item(body: &str, size: usize, overlap: usize) -> Vec<String> {
    fn is_item(line: &str) -> bool {
        let t = line.trim_start();
        if t.starts_with("- ") || t.starts_with("* ") || t.starts_with('•') {
            return true;
        }
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        digits > 0 && t[digits..].starts_with(". ")
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let p = cur.trim().to_string();
        cur.clear();
        if p.is_empty() || p.starts_with('#') {
            return;
        }
        if p.chars().count() <= size {
            out.push(p);
        } else {
            out.extend(split_chars(&p, size, overlap));
        }
    };
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            flush(&mut cur, &mut out);
            continue;
        }
        if is_item(line) && !cur.trim().is_empty() {
            flush(&mut cur, &mut out);
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(t);
    }
    flush(&mut cur, &mut out);
    out
}

fn section_chunks(body: &str, size: usize, overlap: usize) -> Vec<String> {
    let has_body = |sec: &str| {
        sec.lines()
            .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
    };
    let mut sections: Vec<String> = Vec::new();
    let mut cur = String::new();
    for line in body.lines() {
        let is_heading = line.trim_start().starts_with('#');
        if is_heading && !cur.trim().is_empty() {
            if has_body(&cur) {
                sections.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
        cur.push_str(line);
        cur.push('\n');
    }
    if has_body(&cur) {
        sections.push(cur);
    }

    let mut out = Vec::new();
    for sec in sections {
        let sec = sec.trim();
        if sec.is_empty() {
            continue;
        }
        if sec.chars().count() <= size {
            out.push(sec.to_string());
            continue;
        }
        let mut buf = String::new();
        let mut buf_len = 0usize;
        for para in sec.split("\n\n") {
            let para = para.trim();
            if para.is_empty() {
                continue;
            }
            let plen = para.chars().count();
            if plen > size {
                if !buf.trim().is_empty() {
                    out.push(buf.trim().to_string());
                    buf.clear();
                    buf_len = 0;
                }
                out.extend(split_chars(para, size, overlap));
                continue;
            }
            if buf_len > 0 && buf_len + 2 + plen > size {
                out.push(buf.trim().to_string());
                buf.clear();
                buf_len = 0;
            }
            if buf_len > 0 {
                buf.push_str("\n\n");
                buf_len += 2;
            }
            buf.push_str(para);
            buf_len += plen;
        }
        if !buf.trim().is_empty() {
            out.push(buf.trim().to_string());
        }
    }
    out
}

fn split_chars(text: &str, size: usize, overlap: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let end = (i + size).min(chars.len());
        out.push(chars[i..end].iter().collect());
        if end == chars.len() {
            break;
        }
        i = end.saturating_sub(overlap).max(i + 1);
    }
    out
}

fn fnv1a(bytes: &[u8], seed: u64) -> u64 {
    let mut h = seed;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn hash_hex(bytes: &[u8]) -> String {
    format!(
        "{:016x}{:016x}",
        fnv1a(bytes, 0xcbf29ce484222325),
        fnv1a(bytes, 0x84222325cbf29ce4)
    )
}

fn doc_hash(kind: &str, title: &str, body: &str) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(kind.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(title.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(body.as_bytes());
    hash_hex(&bytes)
}

/// The vector of a chunk depends on the embedding model that produced it, so
/// the model is part of the hash: switching engines invalidates every chunk.
fn chunk_hash(model: &str, content: &str) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(model.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(content.as_bytes());
    hash_hex(&bytes)
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut na = 0.0;
    let mut nb = 0.0;
    for i in 0..n {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DbConfig, EmbeddingConfig, EmbeddingEngine};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Deterministic stand-in: three orthogonal axes for three topics, so
    /// cosine ranking is predictable without a model.
    struct FakeEmbedder {
        calls: AtomicUsize,
    }

    impl FakeEmbedder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl Embedder for FakeEmbedder {
        fn model_id(&self) -> &str {
            "fake:v1"
        }
        async fn embed(&self, text: &str, _kind: EmbedKind) -> Result<Vec<f32>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let t = text.to_lowercase();
            Ok(if t.contains("пив") || t.contains("лагер") {
                vec![1.0, 0.0, 0.0]
            } else if t.contains("анекдот") || t.contains("шутк") {
                vec![0.0, 1.0, 0.0]
            } else {
                vec![0.0, 0.0, 1.0]
            })
        }
        fn default_min_score(&self) -> f32 {
            0.5
        }
    }

    fn rag_with(knowledge_dir: &Path, embedder: Arc<FakeEmbedder>) -> (RagIndex, Database) {
        let db = Database::open(DbConfig {
            path: knowledge_dir.join("test.db").to_string_lossy().to_string(),
            max_turns: 10,
            retention_days: 7,
        })
        .unwrap();
        let cfg = RagConfig {
            knowledge_dir: knowledge_dir.to_string_lossy().to_string(),
            top_k: 4,
            chunk_size: 800,
            chunk_overlap: 100,
            embedding: EmbeddingConfig {
                engine: EmbeddingEngine::Fastembed,
                ..Default::default()
            },
            min_score: Some(0.5),
        };
        (RagIndex::new(cfg, db.clone(), embedder), db)
    }

    #[test]
    fn jokes_stay_one_per_chunk_and_headings_are_dropped() {
        let body = "# Анекдоты\n\nПервый анекдот.\n\nВторой анекдот.\n\nТретий анекдот.\n";
        let chunks = chunk_doc("joke", "Анекдоты", body, 800, 100);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| !c.contains('#')));
    }

    #[test]
    fn faq_bullets_become_their_own_chunks() {
        let body = "# FAQ бармена\n\n- Часы работы: пока кран работает.\n- Безалкогольное: есть светлый лагер 0.0.\n- Туалет: коридор налево.\n";
        let chunks = chunk_doc("faq", "FAQ", body, 800, 100);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| !c.contains('#')));
        assert!(chunks[0].contains("Часы работы"));
    }

    #[test]
    fn markdown_sections_are_split_and_oversized_packed() {
        let body = "## Пиво\n\nЛагер, стаут, IPA.\n\n## Закуски\n\nОрехи.\n";
        assert_eq!(chunk_doc("menu", "Меню", body, 800, 100).len(), 2);
        let long = format!("## Раздел\n\n{}", "слово ".repeat(400));
        let chunks = chunk_doc("faq", "FAQ", &long, 200, 20);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.chars().count() <= 200));
    }

    #[tokio::test]
    async fn reindex_embeds_once_and_reuses_unchanged_chunks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("menu.md"),
            "# Меню\n\n## Пиво\n\nСветлый лагер — душевный, 4.8%.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("jokes.md"),
            "# Анекдоты\n\nШутка про пиво раз.\n\nШутка про пиво два.\n",
        )
        .unwrap();
        let embedder = FakeEmbedder::new();
        let (rag, _db) = rag_with(dir.path(), embedder.clone());

        let first = rag.reindex().await.unwrap();
        assert_eq!(first.seeded, 2);
        assert_eq!(first.embedded, 3, "menu section + two jokes");
        assert_eq!(first.reused, 0);
        let calls_after_first = embedder.calls.load(Ordering::SeqCst);
        assert_eq!(calls_after_first, 3);

        let second = rag.reindex().await.unwrap();
        assert_eq!(second.embedded, 0);
        assert_eq!(second.reused, 3);
        assert_eq!(embedder.calls.load(Ordering::SeqCst), calls_after_first);

        // The added doc is indexed by add_doc itself, so the next reindex
        // only reuses it; a file tweak after the seed import is ignored
        // because SQLite is the source of truth.
        std::fs::write(dir.path().join("jokes.md"), "# Анекдоты\n\nИзменено.\n").unwrap();
        rag.add_doc("joke", "Новая шутка", "Шутка про пиво три.", "", "")
            .await
            .unwrap();
        let third = rag.reindex().await.unwrap();
        assert_eq!(third.embedded, 0, "add_doc embedded the added joke");
        assert_eq!(third.reused, 4, "menu + two jokes + the added joke");
        assert_eq!(third.seeded, 0, "edited file does not overwrite the DB");
        assert_eq!(embedder.calls.load(Ordering::SeqCst), calls_after_first + 1);
    }

    #[tokio::test]
    async fn rotation_does_not_repeat_a_joke_until_all_were_told() {
        let dir = tempfile::tempdir().unwrap();
        let embedder = FakeEmbedder::new();
        let (rag, _db) = rag_with(dir.path(), embedder);
        rag.add_doc("joke", "j1", "Первая шутка про пиво.", "", "")
            .await
            .unwrap();
        rag.add_doc("joke", "j2", "Вторая шутка про пиво.", "", "")
            .await
            .unwrap();

        let a = rag.retrieve("привет", "dev").await.unwrap();
        let b = rag.retrieve("привет", "dev").await.unwrap();
        let fresh_a = a.lines().find(|l| l.contains("шутка")).unwrap();
        let fresh_b = b.lines().find(|l| l.contains("шутка")).unwrap();
        assert_ne!(fresh_a, fresh_b, "same joke told twice in a row");
        // Both were told, so the third turn recycles one instead of going dry.
        let c = rag.retrieve("привет", "dev").await.unwrap();
        assert!(c.contains("шутка"));
    }

    #[tokio::test]
    async fn retrieval_answers_by_similarity_above_the_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let embedder = FakeEmbedder::new();
        let (rag, _db) = rag_with(dir.path(), embedder);
        rag.add_doc("menu", "Меню", "Светлый лагер — душевный, 4.8%.", "", "")
            .await
            .unwrap();

        let context = rag
            .retrieve("что есть попить, какое пиво?", "dev")
            .await
            .unwrap();
        assert!(context.contains("лагер"), "{context}");
        // An unrelated query still gets the rotation line (if any), but no menu.
        let unrelated = rag.retrieve("расскажи про космос", "dev").await.unwrap();
        assert!(!unrelated.contains("лагер"), "{unrelated}");
    }

    #[tokio::test]
    async fn persona_is_read_from_the_knowledge_base() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("persona.md"),
            "# Характер\n\nСтарый бармен, говорит коротко.\n",
        )
        .unwrap();
        let embedder = FakeEmbedder::new();
        let (rag, _db) = rag_with(dir.path(), embedder);
        rag.reindex().await.unwrap();
        assert!(rag.persona().contains("Старый бармен"));
    }

    #[tokio::test]
    async fn pending_index_works_before_the_model_loads() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(DbConfig {
            path: dir.path().join("pending.db").to_string_lossy().to_string(),
            max_turns: 10,
            retention_days: 7,
        })
        .unwrap();
        let cfg = RagConfig {
            knowledge_dir: dir.path().to_string_lossy().to_string(),
            top_k: 4,
            chunk_size: 800,
            chunk_overlap: 100,
            embedding: EmbeddingConfig::default(),
            min_score: Some(0.5),
        };
        let rag = RagIndex::pending(cfg, db);
        assert!(!rag.is_ready());
        assert!(rag.reindex().await.is_err(), "no model yet");
        rag.add_doc("joke", "j1", "Шутка про пиво.", "", "")
            .await
            .unwrap();
        let before = rag.retrieve("привет", "dev").await.unwrap();
        assert!(!before.contains("Шутка"), "{before}");

        rag.install_embedder(FakeEmbedder::new()).unwrap();
        assert!(rag.is_ready());
        let stats = rag.reindex().await.unwrap();
        assert_eq!(stats.embedded, 1);
        let after = rag.retrieve("привет", "dev").await.unwrap();
        assert!(after.contains("Шутка"), "{after}");
    }

    #[tokio::test]
    async fn guest_memory_is_scoped_to_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let embedder = FakeEmbedder::new();
        let (rag, _db) = rag_with(dir.path(), embedder);
        rag.remember_guest("device-a", "я вчера рассказывал про пиво")
            .await
            .unwrap();
        let mine = rag.retrieve("про пиво", "device-a").await.unwrap();
        assert!(mine.contains("вчера рассказывал"), "{mine}");
        let other = rag.retrieve("про пиво", "device-b").await.unwrap();
        assert!(!other.contains("вчера рассказывал"), "{other}");
    }

    #[tokio::test]
    #[ignore = "downloads the fastembed model and calibrates the cut-off on live queries"]
    async fn fastembed_live_calibration() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(DbConfig {
            path: dir.path().join("live.db").to_string_lossy().to_string(),
            max_turns: 10,
            retention_days: 7,
        })
        .unwrap();
        let cfg = RagConfig {
            knowledge_dir: "data/knowledge".into(),
            top_k: 4,
            chunk_size: 800,
            chunk_overlap: 100,
            embedding: EmbeddingConfig::default(),
            min_score: None,
        };
        let embedder: Arc<dyn Embedder> = Arc::new(
            crate::embed::FastEmbedder::new("multilingual-e5-small", "data/models").unwrap(),
        );
        let rag = RagIndex::new(cfg, db.clone(), embedder.clone());
        let stats = rag.reindex().await.unwrap();
        eprintln!("reindex stats: {stats:?}");
        let chunks = db.stored_chunks(rag.model_id()).unwrap();
        eprintln!("model={} chunks={}", rag.model_id(), chunks.len());
        rag.remember_guest(
            "dev-live",
            "Вчера я сидел в Питере и пил там отличный стаут",
        )
        .await
        .unwrap();
        for q in [
            "какое пиво есть?",
            "во сколько закрываетесь?",
            "расскажи анекдот про пиво",
            "который час?",
            "как настроить гирлянду",
            "есть ли безалкогольное",
            "где я был вчера?",
            "привет",
            "спасибо",
        ] {
            let qv = embedder.embed(q, EmbedKind::Query).await.unwrap();
            let mut scored: Vec<(f32, String)> = chunks
                .iter()
                .map(|c| {
                    let text: String = c.content.chars().take(70).collect();
                    let flat = text.replace('\n', " ");
                    (cosine(&qv, &c.embedding), format!("[{}] {flat}", c.kind))
                })
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
            eprintln!("\nquery: {q}");
            eprintln!("  all:");
            for (s, t) in scored.iter().take(4) {
                eprintln!("    {s:.3}  {t}");
            }
            eprintln!("  non-rotation:");
            let mut shown = 0;
            for (s, t) in &scored {
                if t.starts_with("[joke]") || t.starts_with("[phrase]") || t.starts_with("[story]")
                {
                    continue;
                }
                eprintln!("    {s:.3}  {t}");
                shown += 1;
                if shown == 4 {
                    break;
                }
            }
            let ctx = rag.retrieve(q, "dev-live").await.unwrap();
            eprintln!("  retrieve:");
            for line in ctx.lines() {
                let short: String = line.chars().take(80).collect();
                eprintln!("    | {short}");
            }
        }
        let again = rag.reindex().await.unwrap();
        eprintln!("second reindex: {again:?}");
    }
}
