use crate::config::{EmbeddingEngine, LlmConfig, RagConfig};
use crate::llm::LlmClient;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// E5 models expect `query: ` / `passage: ` prefixes; without them the two
/// sides of a search land in poorly aligned parts of the space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    Query,
    Passage,
}

#[async_trait]
pub trait Embedder: Send + Sync {
    /// Stable identifier stored next to every vector; switching the model
    /// changes it, so the old chunks are re-embedded instead of mixed in.
    fn model_id(&self) -> &str;
    async fn embed(&self, text: &str, kind: EmbedKind) -> Result<Vec<f32>>;
    /// Cosine cut-off separating a hit from background similarity.
    fn default_min_score(&self) -> f32;
}

pub struct FastEmbedder {
    model: Arc<Mutex<TextEmbedding>>,
    model_id: String,
}

/// E5 multilingual models compress cosine scores into a narrow band: an
/// unrelated pair still sits around 0.8, so only the upper tail is a hit.
/// Calibrated on live bar queries with multilingual-e5-small: noise tops out
/// near 0.830, facts land above 0.833.
const E5_MIN_SCORE: f32 = 0.83;

fn resolve_fastembed_model(name: &str) -> Result<(EmbeddingModel, &'static str)> {
    match name.trim().to_lowercase().as_str() {
        "multilingual-e5-small" => Ok((EmbeddingModel::MultilingualE5Small, "multilingual-e5-small")),
        "multilingual-e5-base" => Ok((EmbeddingModel::MultilingualE5Base, "multilingual-e5-base")),
        "multilingual-e5-large" => Ok((EmbeddingModel::MultilingualE5Large, "multilingual-e5-large")),
        other => Err(anyhow!(
            "unknown fastembed model '{other}' — use multilingual-e5-small, multilingual-e5-base or multilingual-e5-large"
        )),
    }
}

impl FastEmbedder {
    pub fn new(model_name: &str, cache_dir: &str) -> Result<Self> {
        let (model, canonical) = resolve_fastembed_model(model_name)?;
        let mut opts = TextInitOptions::new(model);
        opts.cache_dir = PathBuf::from(cache_dir);
        opts.show_download_progress = false;
        let loaded = TextEmbedding::try_new(opts)
            .with_context(|| format!("fastembed: load {canonical} (cache {cache_dir})"))?;
        Ok(Self {
            model: Arc::new(Mutex::new(loaded)),
            model_id: format!("fastembed:{canonical}"),
        })
    }
}

#[async_trait]
impl Embedder for FastEmbedder {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn embed(&self, text: &str, kind: EmbedKind) -> Result<Vec<f32>> {
        let prefixed = match kind {
            EmbedKind::Query => format!("query: {text}"),
            EmbedKind::Passage => format!("passage: {text}"),
        };
        let model = self.model.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<f32>> {
            let mut m = model.lock().unwrap();
            let mut vecs = m.embed(vec![prefixed], None)?;
            vecs.pop()
                .ok_or_else(|| anyhow!("fastembed returned no vector"))
        })
        .await
        .context("fastembed task")?
    }

    fn default_min_score(&self) -> f32 {
        E5_MIN_SCORE
    }
}

pub struct GeminiEmbedder {
    llm: LlmClient,
    model_id: String,
}

#[async_trait]
impl Embedder for GeminiEmbedder {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn embed(&self, text: &str, _kind: EmbedKind) -> Result<Vec<f32>> {
        self.llm.embed(text).await
    }

    fn default_min_score(&self) -> f32 {
        0.1
    }
}

/// Build the configured embedder. `fastembed` is local and needs no network
/// after the model is cached; `gemini` goes through the cloud `llm` block.
pub fn from_config(rag: &RagConfig, llm_cfg: &LlmConfig) -> Result<Arc<dyn Embedder>> {
    match rag.embedding.engine {
        EmbeddingEngine::Fastembed => Ok(Arc::new(FastEmbedder::new(
            &rag.embedding.model,
            &rag.embedding.cache_dir,
        )?)),
        EmbeddingEngine::Gemini => {
            let model = rag.embedding.model.trim();
            let llm = LlmClient::new(llm_cfg, model)?;
            Ok(Arc::new(GeminiEmbedder {
                llm,
                model_id: format!("gemini:{model}"),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_fastembed_model_names_are_refused_up_front() {
        let err = resolve_fastembed_model("nope").unwrap_err().to_string();
        assert!(err.contains("unknown fastembed model"));
        assert_eq!(
            resolve_fastembed_model("Multilingual-E5-Small").unwrap().1,
            "multilingual-e5-small"
        );
    }

    #[tokio::test]
    #[ignore = "downloads the fastembed models and compares cross-vocabulary matching"]
    async fn compare_e5_models() {
        let pairs = [
            (
                "во сколько закрываетесь?",
                "Часы работы: во сколько открываемся и во сколько закрываемся — паб открыт, пока работает кран, закрываемся поздно, когда уходят последние гости.",
            ),
            (
                "во сколько закрываетесь?",
                "Часы работы: паб открыт, пока работает кран; закрываемся поздно, когда уходят последние гости.",
            ),
            (
                "есть ли безалкогольное",
                "Безалкогольное: есть светлый безалкогольный лагер 0.0 на бутылках (не на кране).",
            ),
            (
                "где тут туалет?",
                "Туалет: где найти туалет — идите по коридору налево.",
            ),
            (
                "можно оплатить картой?",
                "Оплата: можно оплатить картой или наличными у стойки.",
            ),
            (
                "который час?",
                "Часы работы: во сколько открываемся и во сколько закрываемся — паб открыт, пока работает кран, закрываемся поздно, когда уходят последние гости.",
            ),
            (
                "спасибо",
                "Оплата: принимаем карту или наличные у стойки.",
            ),
        ];
        for model in ["multilingual-e5-small"] {
            let emb = FastEmbedder::new(model, "data/models").unwrap();
            eprintln!("\nmodel {}", emb.model_id());
            for (q, p) in pairs {
                let qv = emb.embed(q, EmbedKind::Query).await.unwrap();
                let pv = emb.embed(p, EmbedKind::Passage).await.unwrap();
                let dot: f32 = qv.iter().zip(&pv).map(|(a, b)| a * b).sum();
                let nq: f32 = qv.iter().map(|a| a * a).sum::<f32>().sqrt();
                let np: f32 = pv.iter().map(|a| a * a).sum::<f32>().sqrt();
                eprintln!(
                    "  {:.3}  {q} -> {}",
                    dot / (nq * np),
                    p.chars().take(30).collect::<String>()
                );
            }
        }
    }
}
