use crate::config::{LlmConfig, LlmProvider};
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use tracing::debug;

const FORCED_MAX_TOKENS: u32 = 768;

#[derive(Clone)]
pub struct LlmClient {
    http: Client,
    base_url: String,
    api_key: Option<String>,
    model: String,
    temperature: f32,
    max_tokens: u32,
    embed_model: String,
    provider: LlmProvider,
    reasoning_effort: Option<String>,
}

impl LlmClient {
    pub fn new(cfg: &LlmConfig, embed_model: &str) -> Result<Self> {
        let api_key = cfg.resolve_key();
        if api_key.is_none() && cfg.base_url.starts_with("https://") {
            // Without this the first hint is a 400 on every dialog turn.
            return Err(anyhow!(
                "llm: no API key for {} — set llm.api_key in config.yaml or export {}",
                cfg.base_url,
                cfg.api_key_env
            ));
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_sec))
            .build()?;
        Ok(Self {
            http,
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            api_key,
            model: cfg.model.clone(),
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            embed_model: embed_model.to_string(),
            provider: cfg.provider,
            reasoning_effort: cfg.reasoning_effort.clone(),
        })
    }

    fn request_body(
        &self,
        messages: &[Value],
        tools: Option<&[Value]>,
        require_tools: bool,
    ) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "temperature": self.temperature,
            "max_tokens": self.max_tokens,
        });
        if let Some(tools) = tools {
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.to_vec());
                body["tool_choice"] = json!(if require_tools { "required" } else { "auto" });
                if require_tools && self.provider != LlmProvider::Gemini {
                    // llama.cpp treats "required" as a hint, and a sampled ramble eats
                    // the token budget before the tool block is emitted. Greedy
                    // decoding with headroom is what actually produces tool_calls.
                    // Gemini enforces "required", so this would only flatten the voice.
                    body["temperature"] = json!(0.0);
                    body["max_tokens"] = json!(self.max_tokens.max(FORCED_MAX_TOKENS));
                }
            }
        }
        if self.provider == LlmProvider::Gemini {
            if let Some(effort) = &self.reasoning_effort {
                body["reasoning_effort"] = json!(effort);
            }
        }
        body
    }

    pub async fn chat_completion(
        &self,
        messages: &[Value],
        tools: Option<&[Value]>,
        require_tools: bool,
    ) -> Result<ChatResponse> {
        let body = self.request_body(messages, tools, require_tools);
        let mut req = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        debug!(
            provider = ?self.provider,
            tool_choice = %body["tool_choice"],
            turns = messages.len(),
            tools = tools.map_or(0, |t| t.len()),
            "llm chat request"
        );
        let resp = req.send().await.context("llm http")?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(anyhow!("llm error {status}: {text}"));
        }
        let parsed: ChatResponse = serde_json::from_str(&text).context("parse llm response")?;
        if let Some(c) = parsed.choices.first() {
            let calls = c.message.tool_calls.as_ref().map_or(0, |v| v.len());
            let content = c.message.content.clone().unwrap_or_default();
            let content: String = content.chars().take(80).collect();
            debug!(
                finish = %c.finish_reason,
                calls,
                %content,
                "llm chat response"
            );
        }
        Ok(parsed)
    }

    pub async fn embed(&self, input: &str) -> Result<Vec<f32>> {
        let body = json!({
            "model": self.embed_model,
            "input": input,
        });
        let mut req = self
            .http
            .post(format!("{}/embeddings", self.base_url))
            .json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.context("embed http")?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(anyhow!("embed error {status}: {text}"));
        }
        let parsed: EmbedResponse = serde_json::from_str(&text)?;
        parsed
            .data
            .into_iter()
            .next()
            .map(|d| d.embedding)
            .ok_or_else(|| anyhow!("empty embedding"))
    }
}

#[derive(Debug, Deserialize)]
pub struct ChatResponse {
    pub choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
pub struct Choice {
    pub message: ChatMessage,
    #[serde(default)]
    pub finish_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunction,
    /// Gemini carries the thinking provenance of a function call in
    /// `extra_content.google.thought_signature` and rejects the next request
    /// without it, so anything the server put here must ride back out.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedData>,
}

#[derive(Debug, Deserialize)]
struct EmbedData {
    embedding: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmConfig, LocalLlmConfig};

    fn client(provider: LlmProvider, effort: Option<&str>) -> LlmClient {
        let cfg = LlmConfig {
            base_url: "http://127.0.0.1:8080/v1".into(),
            api_key_env: "BAR_CORE_TEST_ABSENT_KEY".into(),
            api_key: None,
            model: "test-model".into(),
            temperature: 0.7,
            max_tokens: 256,
            timeout_sec: 60,
            provider,
            reasoning_effort: effort.map(str::to_string),
            local: LocalLlmConfig::default(),
        };
        LlmClient::new(&cfg, "test-embed").unwrap()
    }

    #[test]
    fn key_from_config_reaches_the_client() {
        let cfg = LlmConfig {
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key_env: "BAR_CORE_TEST_ABSENT_KEY".into(),
            api_key: Some("pasted-key".into()),
            model: "gemini-flash-lite-latest".into(),
            temperature: 0.7,
            max_tokens: 256,
            timeout_sec: 60,
            provider: LlmProvider::Gemini,
            reasoning_effort: None,
            local: LocalLlmConfig::default(),
        };
        let with_key = LlmClient::new(&cfg, "test-embed").unwrap();
        assert_eq!(with_key.api_key.as_deref(), Some("pasted-key"));

        let without = LlmConfig {
            base_url: "http://127.0.0.1:8080/v1".into(),
            api_key: Some("   ".into()),
            ..cfg
        };
        let with_key = LlmClient::new(&without, "test-embed").unwrap();
        assert_eq!(with_key.api_key, None);
    }

    fn tools() -> Vec<Value> {
        vec![json!({"type": "function", "function": {"name": "device_command"}})]
    }

    #[test]
    fn local_forced_call_buys_tokens_and_decodes_greedily() {
        let body = client(LlmProvider::Openai, None).request_body(&[], Some(&tools()), true);
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(body["max_tokens"], 768);
    }

    #[test]
    fn gemini_forced_call_keeps_persona_sampling() {
        let body = client(LlmProvider::Gemini, None).request_body(&[], Some(&tools()), true);
        assert_eq!(body["tool_choice"], "required");
        assert!(body["temperature"].as_f64().unwrap() > 0.5);
        assert_eq!(body["max_tokens"], 256);
    }

    #[test]
    fn gemini_thought_signature_survives_the_history_round_trip() {
        let gemini: ChatMessage = serde_json::from_str(
            r#"{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"list_devices","arguments":"{}"},"extra_content":{"google":{"thought_signature":"Ct8BkAEjA"}}}]}"#,
        )
        .unwrap();
        let echoed = serde_json::to_value(&gemini).unwrap();
        assert_eq!(
            echoed["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "Ct8BkAEjA"
        );

        // A llama-server reply has no such field; the history must not grow one.
        let local: ChatMessage = serde_json::from_str(
            r#"{"role":"assistant","tool_calls":[{"id":"call_2","type":"function","function":{"name":"list_devices","arguments":"{}"}}]}"#,
        )
        .unwrap();
        let echoed = serde_json::to_value(&local).unwrap();
        assert!(echoed["tool_calls"][0].get("extra_content").is_none());
    }

    #[test]
    fn cloud_base_url_without_a_key_fails_at_startup() {
        let cfg = LlmConfig {
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key_env: "BAR_CORE_TEST_ABSENT_KEY".into(),
            api_key: None,
            model: "gemini-flash-lite-latest".into(),
            temperature: 0.7,
            max_tokens: 256,
            timeout_sec: 60,
            provider: LlmProvider::Gemini,
            reasoning_effort: None,
            local: LocalLlmConfig::default(),
        };
        let err = LlmClient::new(&cfg, "test-embed")
            .err()
            .expect("https without a key must fail")
            .to_string();
        assert!(err.contains("no API key"), "{err}");
        // The key accidentally left in api_key_env (a variable name goes there)
        // must not read as a key either.
        let misfiled = LlmConfig {
            api_key_env: "AQ.somePastedKey".into(),
            ..cfg
        };
        assert!(LlmClient::new(&misfiled, "test-embed").is_err());
    }

    #[test]
    fn reasoning_effort_reaches_only_gemini() {
        let gemini = client(LlmProvider::Gemini, Some("minimal"));
        let body = gemini.request_body(&[], Some(&tools()), false);
        assert_eq!(body["reasoning_effort"], "minimal");
        assert_eq!(body["tool_choice"], "auto");

        let local = client(LlmProvider::Openai, Some("minimal"));
        let body = local.request_body(&[], Some(&tools()), false);
        assert!(body.get("reasoning_effort").is_none());
    }
}
