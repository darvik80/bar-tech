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

    fn expand(&self, template: &str) -> Result<String> {
        let slug = self.account_slug_resolved().unwrap_or_default();
        Ok(template
            .replace("{product_id}", &self.product_id)
            .replace("{account_slug}", &slug)
            .replace("{rules_bus}", &self.rules_bus)
            .replace("{plugin_id}", &self.plugin_id))
    }
}

/// Parse `extplg_{account_slug}_{plugin_id}` → account_slug.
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key_env: String,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    pub timeout_sec: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RagConfig {
    pub knowledge_dir: String,
    pub top_k: usize,
    pub embed_model: String,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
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
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let cfg: AppConfig = serde_yaml::from_str(&raw).context("parse config yaml")?;
        Ok(cfg)
    }

    pub fn resolve_api_key(env_name: &str) -> Option<String> {
        env::var(env_name).ok().filter(|s| !s.is_empty())
    }
}
