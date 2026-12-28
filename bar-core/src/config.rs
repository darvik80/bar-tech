use anyhow::{Context, Result};
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub http: HttpConfig,
    pub mqtt: MqttConfig,
    pub audio: AudioConfig,
    /// Phase-1 voice pipeline controls (default: record-only).
    #[serde(default)]
    pub voice: VoicePipelineConfig,
    pub stt: SttConfig,
    pub tts: TtsConfig,
    pub llm: LlmConfig,
    pub rag: RagConfig,
    pub db: DbConfig,
    /// Device discovery + command tools for the dialog LLM.
    #[serde(default)]
    pub devices: DevicesConfig,
}

/// Voice pipeline stage.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum VoicePhase {
    /// Decode Opus → optional WAV, no STT/LLM/TTS.
    #[default]
    Record,
    /// Decode Opus → chunked streaming STT to log only (no dialog/TTS).
    Listen,
    /// Full STT → dialog → TTS path.
    Full,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VoicePipelineConfig {
    #[serde(default)]
    pub phase: VoicePhase,
    #[serde(default = "default_recordings_dir")]
    pub recordings_dir: String,
    /// When false, skip WAV files and `create_dir_all` (STT can still run).
    #[serde(default = "default_write_wav")]
    pub write_wav: bool,
    /// Drop record-phase WAVs shorter than this (ms @ 16 kHz mono s16).
    #[serde(default = "default_min_recording_ms")]
    pub min_recording_ms: u64,
    /// Record phase: rotate WAV files every N ms while uplink continues (0 = only on EOS).
    /// Also used as fallback STT chunk size when `stt_chunk_ms` unset historically.
    #[serde(default = "default_wav_chunk_ms")]
    pub wav_chunk_ms: u64,
    /// Streaming STT: PCM chunk length (ms @ 16 kHz) before Whisper call.
    #[serde(default = "default_stt_chunk_ms")]
    pub stt_chunk_ms: u64,
    /// Full-phase STT: treat below this whole-buffer RMS as silence.
    #[serde(default = "default_min_rms")]
    pub min_rms: f32,
}

impl Default for VoicePipelineConfig {
    fn default() -> Self {
        Self {
            phase: VoicePhase::Record,
            recordings_dir: default_recordings_dir(),
            write_wav: default_write_wav(),
            min_recording_ms: default_min_recording_ms(),
            wav_chunk_ms: default_wav_chunk_ms(),
            stt_chunk_ms: default_stt_chunk_ms(),
            min_rms: default_min_rms(),
        }
    }
}

impl VoicePipelineConfig {
    pub fn stt_chunk_bytes(&self) -> usize {
        let ms = if self.stt_chunk_ms > 0 {
            self.stt_chunk_ms
        } else {
            self.wav_chunk_ms.max(1000)
        };
        ((ms as f64) * 16000.0 * 2.0 / 1000.0) as usize
    }

    pub fn wav_chunk_bytes(&self) -> usize {
        if !self.write_wav || self.wav_chunk_ms == 0 {
            0
        } else {
            ((self.wav_chunk_ms as f64) * 16000.0 * 2.0 / 1000.0) as usize
        }
    }
}

fn default_recordings_dir() -> String {
    "data/recordings".into()
}

fn default_write_wav() -> bool {
    false
}

fn default_min_recording_ms() -> u64 {
    1000
}

fn default_wav_chunk_ms() -> u64 {
    60_000
}

fn default_stt_chunk_ms() -> u64 {
    3_000
}

fn default_min_rms() -> f32 {
    12.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpConfig {
    pub bind: String,
    pub port: u16,
}

/// MQTT credentials for an **iot-platform-go external plugin**.
///
/// Register once via Settings → External Plugins or
/// `POST /api/v1/plugins/external`, then put `mqtt_user` / `mqtt_pass` here.
/// Username form: `extplg_{account_slug}_{plugin_id}`.
#[derive(Debug, Clone, Deserialize)]
pub struct MqttConfig {
    /// `mqtt://host:1883` or `mqtts://…` (TLS if needed later).
    pub broker: String,
    /// Plugin id as registered on the platform (slug).
    pub plugin_id: String,
    /// Device product to serve (e.g. `Main`). Empty = all products in account.
    #[serde(default)]
    pub product_id: String,
    /// `extplg_{account_slug}_{plugin_id}` from registration response.
    pub username: String,
    pub password: String,
    /// Rules bus prefix from registration (`rules_bus`), default `platform/v1`.
    #[serde(default = "default_rules_bus")]
    pub rules_bus: String,
    /// Optional override; otherwise parsed from `username`.
    #[serde(default)]
    pub account_slug: String,
    /// Optional full subscribe override. Else `{rules_bus}/events/{slug}/#`.
    #[serde(default)]
    pub events_subscribe: String,
    /// Optional commands prefix override.
    /// Else `{rules_bus}/commands/{slug}/{product_id}`.
    #[serde(default)]
    pub commands_prefix: String,
    /// Platform base URL for optional auto-register, e.g. `https://iot.cogitor.dev`.
    #[serde(default)]
    pub platform_url: String,
    /// Env var with admin JWT for `POST /api/v1/plugins/external` (optional).
    #[serde(default = "default_register_token_env")]
    pub register_token_env: String,
}

fn default_rules_bus() -> String {
    "platform/v1".into()
}

fn default_register_token_env() -> String {
    "IOT_ADMIN_TOKEN".into()
}

impl MqttConfig {
    /// Account slug from config or `extplg_{slug}_{plugin_id}` username.
    pub fn account_slug_resolved(&self) -> Result<String> {
        if !self.account_slug.is_empty() {
            return Ok(self.account_slug.clone());
        }
        account_slug_from_user(&self.username)
    }

    pub fn events_topic(&self) -> Result<String> {
        if !self.events_subscribe.is_empty() {
            return Ok(self.expand(&self.events_subscribe)?);
        }
        let slug = self.account_slug_resolved()?;
        if self.product_id.is_empty() {
            Ok(format!("{}/events/{}/#", self.rules_bus, slug))
        } else {
            Ok(format!(
                "{}/events/{}/{}/#",
                self.rules_bus, slug, self.product_id
            ))
        }
    }

    /// Prefix before `/{device_id}/rpc` (no trailing slash).
    pub fn commands_product_prefix(&self) -> Result<String> {
        if !self.commands_prefix.is_empty() {
            return Ok(self.expand(&self.commands_prefix)?);
        }
        let slug = self.account_slug_resolved()?;
        let product = if self.product_id.is_empty() {
            "{product_id}"
        } else {
            self.product_id.as_str()
        };
        Ok(format!("{}/commands/{}/{}", self.rules_bus, slug, product))
    }

    fn discovery_plugin_id_resolved(&self) -> Result<String> {
        if let Some(id) = plugin_id_from_user(&self.username) {
            return Ok(id);
        }
        let id = self.plugin_id.trim();
        if id.is_empty() {
            return Err(anyhow::anyhow!("plugin_id missing in config and username"));
        }
        Ok(id.to_string())
    }

    /// `{rules_bus}/commands/{account_slug}/_platform/{plugin_id}/discovery`
    pub fn discovery_command_topic(&self) -> Result<String> {
        let slug = self.account_slug_resolved()?;
        let plugin_id = self.discovery_plugin_id_resolved()?;
        Ok(format!(
            "{}/commands/{}/_platform/{}/discovery",
            self.rules_bus.trim_end_matches('/'),
            slug,
            plugin_id
        ))
    }

    /// `{rules_bus}/events/{account_slug}/_platform/{plugin_id}/discovery/reply`
    pub fn discovery_reply_topic(&self) -> Result<String> {
        let slug = self.account_slug_resolved()?;
        let plugin_id = self.discovery_plugin_id_resolved()?;
        Ok(format!(
            "{}/events/{}/_platform/{}/discovery/reply",
            self.rules_bus.trim_end_matches('/'),
            slug,
            plugin_id
        ))
    }

    fn expand(&self, template: &str) -> Result<String> {
        let slug = self.account_slug_resolved().unwrap_or_default();
        Ok(template
            .replace("{product_id}", &self.product_id)
            .replace("{account_slug}", &slug)
            .replace("{rules_bus}", &self.rules_bus)
            .replace("{plugin_id}", &self.plugin_id))
    }
}

/// Parse `extplg_{account_slug}_{plugin_id}` → account_slug (first segment after prefix).
pub fn account_slug_from_user(mqtt_user: &str) -> Result<String> {
    let rest = mqtt_user
        .strip_prefix("extplg_")
        .with_context(|| format!("mqtt user must start with extplg_: {mqtt_user}"))?;
    let (slug, _) = rest
        .split_once('_')
        .filter(|(s, rest)| !s.is_empty() && !rest.is_empty())
        .with_context(|| format!("mqtt user must be extplg_{{slug}}_{{plugin}}: {mqtt_user}"))?;
    Ok(slug.to_string())
}

/// Parse `extplg_{account_slug}_{plugin_id}` → plugin_id (everything after the first `_`).
pub fn plugin_id_from_user(mqtt_user: &str) -> Option<String> {
    let rest = mqtt_user.strip_prefix("extplg_")?;
    let (slug, plugin) = rest.split_once('_')?;
    if slug.is_empty() || plugin.is_empty() {
        return None;
    }
    Some(plugin.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioConfig {
    pub udp_bind: String,
    pub udp_port: u16,
    pub advertise_ip: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceMode {
    Local,
    Cloud,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SttConfig {
    pub mode: VoiceMode,
    /// sherpa-onnx online websocket, e.g. ws://127.0.0.1:6006. Empty = Whisper on EOS.
    #[serde(default)]
    pub stream_url: String,
    pub local: SttLocalConfig,
    pub cloud: CloudVoiceConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SttLocalConfig {
    pub base_url: String,
    pub language: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CloudVoiceConfig {
    pub base_url: String,
    pub api_key_env: String,
    pub model: String,
    #[serde(default)]
    pub voice: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TtsConfig {
    pub mode: VoiceMode,
    pub local: TtsLocalConfig,
    pub cloud: CloudVoiceConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TtsLocalConfig {
    pub binary_path: String,
    pub model_dir: String,
    pub voice: String,
    /// Piper's HTTP server, e.g. `http://127.0.0.1:5009`. Empty means spawning
    /// the CLI per reply, which reloads the voice for every answer.
    #[serde(default)]
    pub base_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key_env: String,
    /// Literal key, for the gitignored `config.yaml` only. Wins over `api_key_env`.
    #[serde(default)]
    pub api_key: Option<String>,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    pub timeout_sec: u64,
    #[serde(default)]
    pub provider: LlmProvider,
    /// Gemini only: thinking budget passed as `reasoning_effort`
    /// (none, minimal, low, medium, high). Ignored by other providers.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Optional local mini-model for simple device commands. Disabled by
    /// default: the whole turn goes to the cloud model above.
    #[serde(default)]
    pub local: LocalLlmConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LocalLlmConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_local_llm_url")]
    pub base_url: String,
    #[serde(default = "default_local_llm_model")]
    pub model: String,
    #[serde(default = "default_local_llm_timeout")]
    pub timeout_sec: u64,
}

impl Default for LocalLlmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_local_llm_url(),
            model: default_local_llm_model(),
            timeout_sec: default_local_llm_timeout(),
        }
    }
}

fn default_local_llm_url() -> String {
    "http://127.0.0.1:8080/v1".into()
}

fn default_local_llm_model() -> String {
    "local".into()
}

fn default_local_llm_timeout() -> u64 {
    20
}

/// Chat-completions dialect of the `llm` block.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    /// OpenAI-shaped API: llama-server, LM Studio, vLLM, api.openai.com.
    #[default]
    Openai,
    /// Gemini behind its OpenAI-compatible layer
    /// (`https://generativelanguage.googleapis.com/v1beta/openai`).
    Gemini,
}

impl LlmConfig {
    /// Literal `api_key` first, then the variable named by `api_key_env`.
    pub fn resolve_key(&self) -> Option<String> {
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| AppConfig::resolve_api_key(&self.api_key_env))
    }

    /// Client config for the optional local mini-model, or `None` when the
    /// option is off (the default: everything goes to the cloud model).
    pub fn local_chat(&self) -> Option<LlmConfig> {
        if !self.local.enabled {
            return None;
        }
        Some(LlmConfig {
            base_url: self.local.base_url.clone(),
            api_key_env: String::new(),
            api_key: None,
            model: self.local.model.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            timeout_sec: self.local.timeout_sec,
            provider: LlmProvider::Openai,
            reasoning_effort: None,
            local: LocalLlmConfig::default(),
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RagConfig {
    pub knowledge_dir: String,
    pub top_k: usize,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    #[serde(default)]
    pub embedding: EmbeddingConfig,
    /// Cosine cut-off; `None` picks a default suited for the embedding model.
    #[serde(default)]
    pub min_score: Option<f32>,
}

/// Where the vectors come from. `fastembed` runs a small multilingual ONNX
/// model in-process; `gemini` calls the cloud `llm` endpoint's `/embeddings`.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingEngine {
    #[default]
    Fastembed,
    Gemini,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddingConfig {
    #[serde(default)]
    pub engine: EmbeddingEngine,
    #[serde(default = "default_embedding_model")]
    pub model: String,
    /// Fastembed model cache (downloaded once from Hugging Face).
    #[serde(default = "default_models_dir")]
    pub cache_dir: String,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            engine: EmbeddingEngine::Fastembed,
            model: default_embedding_model(),
            cache_dir: default_models_dir(),
        }
    }
}

fn default_embedding_model() -> String {
    "multilingual-e5-small".into()
}

fn default_models_dir() -> String {
    "data/models".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct DbConfig {
    pub path: String,
    pub max_turns: usize,
    pub retention_days: u32,
}

impl AppConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw =
            fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
        let cfg: AppConfig = serde_yaml::from_str(&raw).context("parse config yaml")?;
        Ok(cfg)
    }

    pub fn resolve_api_key(env_name: &str) -> Option<String> {
        env::var(env_name).ok().filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DevicesConfig {
    /// Expose devices discovered from MQTT events to the dialog LLM.
    #[serde(default = "default_devices_enabled")]
    pub enabled: bool,
    /// Human names the LLM searches by, e.g. `гирлянда: esp32-s3-garland`.
    #[serde(default)]
    pub aliases: std::collections::HashMap<String, String>,
}

impl Default for DevicesConfig {
    fn default() -> Self {
        Self {
            enabled: default_devices_enabled(),
            aliases: std::collections::HashMap::new(),
        }
    }
}

fn default_devices_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let yaml = include_str!("../config.example.yaml");
        let cfg: AppConfig = serde_yaml::from_str(yaml)
            .context("config.example.yaml")
            .unwrap();
        assert_eq!(cfg.llm.provider, LlmProvider::Openai);
    }

    #[test]
    fn llm_provider_defaults_to_openai_and_gemini_switch_parses() {
        let local: LlmConfig = serde_yaml::from_str(
            "base_url: http://127.0.0.1:8080/v1\napi_key_env: OPENAI_API_KEY\nmodel: local\ntemperature: 0.7\nmax_tokens: 256\ntimeout_sec: 60\n",
        )
        .unwrap();
        assert_eq!(local.provider, LlmProvider::Openai);
        assert_eq!(local.reasoning_effort, None);

        let cloud: LlmConfig = serde_yaml::from_str(
            "base_url: https://generativelanguage.googleapis.com/v1beta/openai\napi_key_env: GEMINI_API_KEY\nmodel: gemini-flash-lite-latest\ntemperature: 0.7\nmax_tokens: 256\ntimeout_sec: 60\nprovider: gemini\nreasoning_effort: minimal\n",
        )
        .unwrap();
        assert_eq!(cloud.provider, LlmProvider::Gemini);
        assert_eq!(cloud.reasoning_effort.as_deref(), Some("minimal"));
    }

    #[test]
    fn literal_api_key_placeholder_is_ignored() {
        let yaml = "base_url: https://generativelanguage.googleapis.com/v1beta/openai\napi_key_env: BAR_CORE_TEST_ABSENT_KEY\nmodel: gemini-flash-lite-latest\ntemperature: 0.7\nmax_tokens: 256\ntimeout_sec: 60\nprovider: gemini\n";

        let pasted: LlmConfig =
            serde_yaml::from_str(&format!("{yaml}api_key: pasted-key\n")).unwrap();
        assert_eq!(pasted.resolve_key().as_deref(), Some("pasted-key"));

        // An empty placeholder must not look like a key: the env var still wins.
        let blank: LlmConfig = serde_yaml::from_str(&format!("{yaml}api_key: \"\"\n")).unwrap();
        assert_eq!(blank.resolve_key(), None);

        let omitted: LlmConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(omitted.resolve_key(), None);
    }

    #[test]
    fn rag_embedding_defaults_to_local_fastembed() {
        let rag: RagConfig = serde_yaml::from_str(
            "knowledge_dir: data/knowledge\ntop_k: 4\nchunk_size: 800\nchunk_overlap: 100\n",
        )
        .unwrap();
        assert_eq!(rag.embedding.engine, EmbeddingEngine::Fastembed);
        assert_eq!(rag.embedding.model, "multilingual-e5-small");
        assert_eq!(rag.min_score, None);
    }

    #[test]
    fn gemini_embedding_is_opt_in() {
        let rag: RagConfig = serde_yaml::from_str(
            "knowledge_dir: k\ntop_k: 4\nchunk_size: 800\nchunk_overlap: 100\nembedding:\n  engine: gemini\n  model: gemini-embedding-001\n",
        )
        .unwrap();
        assert_eq!(rag.embedding.engine, EmbeddingEngine::Gemini);
        assert_eq!(rag.embedding.model, "gemini-embedding-001");
    }

    #[test]
    fn local_mini_model_is_off_by_default_and_opts_in_by_flag() {
        let yaml = "base_url: http://127.0.0.1:8080/v1\napi_key_env: X\nmodel: m\ntemperature: 0.7\nmax_tokens: 256\ntimeout_sec: 60\n";
        let cfg: LlmConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(!cfg.local.enabled);
        assert!(cfg.local_chat().is_none());

        let cfg: LlmConfig = serde_yaml::from_str(&format!(
            "{yaml}local:\n  enabled: true\n  base_url: http://127.0.0.1:8081/v1\n  model: mini\n"
        ))
        .unwrap();
        let local = cfg.local_chat().expect("enabled local model");
        assert_eq!(local.base_url, "http://127.0.0.1:8081/v1");
        assert_eq!(local.model, "mini");
        assert_eq!(local.provider, LlmProvider::Openai);
        assert!(local.local_chat().is_none(), "no recursion into local");
    }

    #[test]
    fn discovery_topics_derive_from_user() {
        let cfg = MqttConfig {
            broker: "mqtt://localhost:1883".into(),
            plugin_id: "ignored-config-id".into(),
            product_id: "Main".into(),
            username: "extplg_def_bar-core".into(),
            password: "secret".into(),
            rules_bus: "platform/v1".into(),
            account_slug: String::new(),
            events_subscribe: String::new(),
            commands_prefix: String::new(),
            platform_url: String::new(),
            register_token_env: "IOT_ADMIN_TOKEN".into(),
        };
        assert_eq!(
            cfg.discovery_command_topic().unwrap(),
            "platform/v1/commands/def/_platform/bar-core/discovery"
        );
        assert_eq!(
            cfg.discovery_reply_topic().unwrap(),
            "platform/v1/events/def/_platform/bar-core/discovery/reply"
        );
        assert_eq!(
            plugin_id_from_user("extplg_under_score_id").as_deref(),
            Some("score_id")
        );
    }
}
