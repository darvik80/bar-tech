use crate::llm::LlmClient;
use crate::rag::RagIndex;
use crate::storage::{Database, Message};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::{info, warn};

const MAX_TOOL_ITERATIONS: usize = 5;
const MAX_FORCED_RETRIES: usize = 2;

// Misspellings matter: STT hears the garland as "герланда", "герланд", "верлянд".
// A tool_choice of "required" leaves the model no way out but to invent a write, so the
// trigger has to name both what to do and what to do it to. "включая", "режим игры",
// "устройство зависло" are not commands.
const LIGHT_TARGETS: &[&str] = &[
    "гирлянд",
    "гирлян",
    "герлянд",
    "герлян",
    "гарлянд",
    "герланд",
    "верлянд",
    "garland",
    "подсвет",
    "светодиод",
    "яркост",
    "лампоч",
    "свет",
    "эффект",
    "режим",
    "радуг",
    "устройств",
];
const LIGHT_VERBS: &[&str] = &[
    "включ",
    "выключ",
    "отключ",
    "погас",
    "зажг",
    "разожг",
    "потуш",
    "туш",
    "гас",
    "приглуш",
    "поставь",
    "сделай",
    "убав",
    "прибав",
    "подкрут",
    "смен",
    "ярче",
    "темнее",
    "потемн",
];
// A bare comparative can only be about the light, so it needs no target.
const LIGHT_SOLO: &[&str] = &["ярче", "темнее", "потемн", "приглуш"];

const CLAIM_HINTS: &[&str] = &[
    "выключ",
    "включ",
    "отключ",
    "погас",
    "зажг",
    "загор",
    "яркост",
    "эффект",
    "настро",
    "измен",
    "нали",
    "гирлянд",
    "герланд",
];

const SYSTEM_PROMPT_RU: &str = r#"### ПРАВИЛА:
- Обращайся к гостю «босс» — в каждом ответе, по-русски и без других обращений (не «друг», не «товарищ»).
- Только простой текст, без markdown. Ответы короткие, 1–2 фразы: их читают вслух.
- Трогай устройства только когда гость прямо об этом попросил. Приветствие, вопрос, шум в зале или собственная идея «было бы здорово» — не просьба: ничего не включай и не меняй.
- Используйте инструмент pour, когда гость просит налить/разлить напиток.
- Для управления устройствами используйте инструменты. device_id бери из списка ИЗВЕСТНЫЕ УСТРОЙСТВА; если устройства там нет — сначала list_devices (например, запрос «гирлянда»). Никогда не выдумывайте device_id.
- Гирлянда: device_command с method "extension".
  - Выключить свет — params {"action":"config-set","name":"garland","config":{"mode":"effect","effect":"off"}}.
  - Включить или сменить эффект — тот же config-set, но всегда вместе с "mode":"effect": {"config":{"mode":"effect","effect":"rainbow"}} (эффекты: white, warm, red, green, blue, blink, strobe, breathe, chase, comet, scanner, fill, theater, sparkle, fire, rainbow, police, christmas). Яркость — {"config":{"brightness":200}}, 0..255.
  - Автоматическую смену эффектов включай только по прямой просьбе: {"config":{"mode":"auto"}}. Пока mode=auto, поле effect устройство игнорирует — свет не погаснет и не сменит эффект.
  - Просто «включи» без названия эффекта — ставь effect "rainbow"; «выключи» — effect "off".
  - Действия "start" и "stop" трогай только если гость прямо просит запустить или остановить расширение, а не свет.
  - О состоянии говори только по результату инструмента: config-get с "mode":"effect" и effect "off" — выключено; "mode":"effect" с другим эффектом — включено; "mode":"auto" — гирлянда сама перебирает эффекты, и тогда про effect ничего не утверждай.
  - Если гость спрашивает (какая яркость, что горит) — ничего не меняй: один вызов device_command method "extension" с params {"action":"config-get","name":"garland"}. Ответ инструмента уже содержит текущий config — не перечитывай его вторым вызовом и не проверяй свою запись чтением.
- Если устройство offline, честно скажите об этом.
- Никогда не выходите из роли.
"#;

#[async_trait]
pub trait PourExecutor: Send + Sync {
    async fn pour(&self, device_id: &str, tap_id: i64, ml: i64) -> Result<String>;
}

#[async_trait]
pub trait DeviceController: Send + Sync {
    async fn list_devices(&self, query: &str) -> Result<String>;
    async fn command(&self, device_id: &str, method: &str, params: Value) -> Result<String>;
    /// Already-known devices as one prompt block, without a platform round trip.
    async fn catalog(&self) -> Result<String> {
        Ok(String::new())
    }
}

pub struct DialogEngine {
    db: Database,
    llm: LlmClient,
    /// Optional local mini-model for device commands (`llm.local.enabled`).
    /// Off by default: the whole turn goes to `llm`.
    local_llm: Option<LlmClient>,
    rag: Arc<RagIndex>,
    pour: Arc<dyn PourExecutor>,
    devices: Arc<dyn DeviceController>,
}

struct LoopOutcome {
    reply_text: String,
    tool_executed: bool,
}

impl DialogEngine {
    pub fn new(
        db: Database,
        llm: LlmClient,
        local_llm: Option<LlmClient>,
        rag: Arc<RagIndex>,
        pour: Arc<dyn PourExecutor>,
        devices: Arc<dyn DeviceController>,
    ) -> Self {
        Self {
            db,
            llm,
            local_llm,
            rag,
            pour,
            devices,
        }
    }

    pub async fn process_utterance(&self, device_id: &str, text: &str) -> Result<String> {
        let _device = self.db.get_or_create_device(device_id)?;
        self.db.add_message(&Message {
            device_id: device_id.to_string(),
            role: "user".into(),
            content: text.to_string(),
        })?;

        let action = looks_like_device_action(text);
        let device_question = mentions_device(text);
        let mut system = String::new();
        let persona = self.rag.persona();
        if !persona.is_empty() {
            system.push_str(persona.trim());
            system.push_str("\n\n");
        }
        system.push_str(SYSTEM_PROMPT_RU);
        if action || device_question {
            let catalog = self.devices.catalog().await.unwrap_or_default();
            if !catalog.is_empty() {
                system.push_str("\n\n### ИЗВЕСТНЫЕ УСТРОЙСТВА (имя | device_id | статус):\n");
                system.push_str(&catalog);
                system.push_str("\nУстройство из этого списка зови напрямую по device_id через device_command; list_devices нужен только для устройства вне списка.\n");
            }
        } else {
            // Embeddings run in-process now, so the knowledge context costs
            // milliseconds instead of a cloud round trip inside the turn.
            let context = self.rag.retrieve(text, device_id).await.unwrap_or_default();
            if !context.is_empty() {
                system.push_str("\n\n### КОНТЕКСТ ИЗ БАЗЫ ЗНАНИЙ (бери, что относится к делу; строку «свежее» можно ввернуть, только если она к месту):\n");
                system.push_str(&context);
            }
        }
        let history = self.db.get_messages(device_id, self.db.max_turns())?;
        let mut messages: Vec<Value> = vec![json!({"role":"system","content": system})];
        for m in history {
            // Assistant turns written before tool calls were enforced claim actions
            // that never happened; replaying them teaches the model to answer
            // instead of calling a tool. On a command turn even honest replies pull
            // the model toward prose, and llama.cpp follows prose over tool_choice.
            if m.role == "assistant" && (action || unverified_action_claim(&m.content)) {
                continue;
            }
            match messages.last_mut() {
                Some(last) if last["role"] == m.role => {
                    let prev = last["content"].as_str().unwrap_or("").to_string();
                    last["content"] = json!(format!("{prev}\n{}", m.content));
                }
                _ => messages.push(json!({"role": m.role, "content": m.content})),
            }
        }

        let tools = tools_schema();
        let base_messages = messages.clone();
        let mut outcome = if let (Some(local), true) = (&self.local_llm, action) {
            match self
                .run_tool_loop(local, device_id, text, messages, &tools, action)
                .await
            {
                Ok(out) if out.tool_executed => out,
                Ok(_) => {
                    warn!(%device_id, "local model answered without a tool call — escalating to cloud");
                    self.run_tool_loop(&self.llm, device_id, text, base_messages, &tools, action)
                        .await?
                }
                Err(e) => {
                    warn!(%device_id, error = %e, "local model failed — escalating to cloud");
                    self.run_tool_loop(&self.llm, device_id, text, base_messages, &tools, action)
                        .await?
                }
            }
        } else {
            self.run_tool_loop(&self.llm, device_id, text, messages, &tools, action)
                .await?
        };

        if action && !outcome.tool_executed {
            warn!(%device_id, %text, "device action requested without tool call");
            outcome.reply_text =
                "Не смог выполнить команду устройства: инструмент не вызван.".into();
        }
        let mut reply_text = outcome.reply_text;
        if reply_text.is_empty() {
            reply_text = "Не расслышал, повтори пожалуйста".into();
        }

        self.db.add_message(&Message {
            device_id: device_id.to_string(),
            role: "assistant".into(),
            content: reply_text.clone(),
        })?;
        // Remember what the guest talked about so a later visit can pick the
        // thread up again. Commands and device questions are not memories.
        if !action && !device_question && text.chars().count() >= 12 {
            if let Err(e) = self.rag.remember_guest(device_id, text).await {
                warn!(%device_id, error = %e, "guest memory write failed");
            }
        }
        info!(%device_id, reply = %reply_text.chars().take(80).collect::<String>(), "dialog done");
        Ok(reply_text)
    }

    async fn run_tool_loop(
        &self,
        llm: &LlmClient,
        device_id: &str,
        utterance: &str,
        mut messages: Vec<Value>,
        tools: &[Value],
        action: bool,
    ) -> Result<LoopOutcome> {
        let mut reply_text = String::new();
        let mut tool_executed = false;
        let mut require_tools = action;
        let mut forced_retries = 0usize;

        for _ in 0..MAX_TOOL_ITERATIONS {
            let resp = llm
                .chat_completion(&messages, Some(tools), require_tools)
                .await?;
            let message = resp
                .choices
                .first()
                .map(|c| c.message.clone())
                .ok_or_else(|| anyhow::anyhow!("empty llm choices"))?;

            if let Some(tool_calls) = &message.tool_calls {
                if !tool_calls.is_empty() {
                    require_tools = false;
                    info!(
                        %device_id,
                        calls = tool_calls.len(),
                        names = %tool_calls
                            .iter()
                            .map(|tc| tc.function.name.as_str())
                            .collect::<Vec<_>>()
                            .join(","),
                        "tool_calls"
                    );
                    messages.push(json!({
                        "role": "assistant",
                        "content": message.content.clone().unwrap_or_default(),
                        "tool_calls": tool_calls,
                    }));
                    for tc in tool_calls {
                        let (content, resend) = match self
                            .execute_tool(
                                device_id,
                                utterance,
                                &tc.function.name,
                                &tc.function.arguments,
                            )
                            .await
                        {
                            Ok(v) => v,
                            Err(e) => (format!("error: {e}"), false),
                        };
                        info!(
                            %device_id,
                            tool = %tc.function.name,
                            arguments = %tc.function.arguments,
                            result = %content.chars().take(120).collect::<String>(),
                            "tool result"
                        );
                        tool_executed = true;
                        if resend && forced_retries < MAX_FORCED_RETRIES {
                            forced_retries += 1;
                            require_tools = true;
                        }
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": tc.id,
                            "content": content,
                        }));
                    }
                    continue;
                }
            }

            if action && !tool_executed && forced_retries < MAX_FORCED_RETRIES {
                forced_retries += 1;
                let ignored = message.content.clone().unwrap_or_default();
                let ignored: String = ignored.chars().take(60).collect();
                warn!(
                    %device_id,
                    attempt = forced_retries,
                    %ignored,
                    "tool_choice ignored — asking again, answer kept out of context"
                );
                require_tools = true;
                continue;
            }

            reply_text = message
                .content
                .clone()
                .or(message.reasoning_content.clone())
                .unwrap_or_default();
            break;
        }

        Ok(LoopOutcome {
            reply_text,
            tool_executed,
        })
    }

    async fn execute_tool(
        &self,
        device_id: &str,
        utterance: &str,
        name: &str,
        arguments: &str,
    ) -> Result<(String, bool)> {
        match name {
            "pour" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let tap_id = args.get("tap_id").and_then(|v| v.as_i64()).unwrap_or(1);
                let ml = args.get("ml").and_then(|v| v.as_i64()).unwrap_or(300);
                info!(%device_id, tap_id, ml, "tool pour");
                self.pour
                    .pour(device_id, tap_id, ml)
                    .await
                    .map(|s| (s, false))
            }
            "list_devices" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                info!(%device_id, query, "tool list_devices");
                self.devices.list_devices(query).await.map(|s| (s, false))
            }
            "device_command" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let target = args
                    .get("device_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if target.is_empty() {
                    return Ok((
                        "error: device_id is required; call list_devices first".into(),
                        false,
                    ));
                }
                let method = args.get("method").and_then(|v| v.as_str()).unwrap_or("");
                if method.is_empty() {
                    return Ok(("error: method is required".into(), false));
                }
                let params = args.get("params").cloned().unwrap_or(json!({}));
                if let Some(hint) = incomplete_rpc(method, &params) {
                    warn!(%device_id, %method, hint, "incomplete rpc — not sent");
                    return Ok((format!("error: {hint}"), true));
                }
                info!(%device_id, target, %method, "tool device_command");
                let res = self.devices.command(target, method, params.clone()).await?;
                // Only a write the device itself confirmed becomes a bar event;
                // a timeout or a refusal is not a story to retell.
                if res.contains(" applied on ") {
                    let body = format!(
                        "Гость попросил: «{}». Выполнено: {} {}",
                        utterance.trim(),
                        method,
                        params
                    );
                    if let Err(e) = self.rag.record_event(device_id, &body).await {
                        warn!(%device_id, error = %e, "bar event write failed");
                    }
                }
                Ok((res, false))
            }
            other => {
                warn!(tool = other, "unknown tool");
                Ok((format!("unknown tool {other}"), false))
            }
        }
    }
}

/// An `extension` RPC without `action` is answered with 400 by the firmware and
/// changes nothing, yet the platform accepts the publish — so the guest hears
/// «готово» about a light that never moved. Forced decoding over a schema-free
/// `params` object is exactly how such a call arrives; refusing it costs one model
/// lap instead of the whole request.
fn incomplete_rpc(method: &str, params: &Value) -> Option<&'static str> {
    if params.as_object().map(|o| o.is_empty()).unwrap_or(false) {
        return Some("params is empty — resend device_command with a real params object");
    }
    if method != "extension" {
        return None;
    }
    let action = params.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if action.is_empty() {
        return Some(
            "params.action is required: \"config-set\" to change the light, \"config-get\" to read it",
        );
    }
    if params
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        return Some("params.name is required: \"garland\"");
    }
    if action == "config-set" {
        let cfg = params.get("config");
        if !cfg.map(|c| c.is_object()).unwrap_or(false) {
            return Some(
                "config-set needs params.config: {\"mode\":\"effect\",\"effect\":\"off\"} switches the light off, {\"mode\":\"effect\",\"effect\":\"rainbow\"} switches it on",
            );
        }
        // While mode is "auto" the device ignores `effect` entirely, so an effect
        // on its own is a command that looks applied and changes nothing.
        let has_effect = cfg
            .and_then(|c| c.get("effect"))
            .map(|v| !v.is_null())
            .unwrap_or(false);
        let has_mode = cfg
            .and_then(|c| c.get("mode"))
            .map(|v| !v.is_null())
            .unwrap_or(false);
        if has_effect && !has_mode {
            return Some(
                "an effect needs its mode: send config {\"mode\":\"effect\",\"effect\":\"...\"} — in mode \"auto\" the device ignores effect",
            );
        }
    }
    None
}

fn looks_like_device_action(text: &str) -> bool {
    let t = text.to_lowercase();
    if LIGHT_SOLO.iter().any(|h| t.contains(h)) {
        return true;
    }
    LIGHT_TARGETS.iter().any(|h| t.contains(h)) && LIGHT_VERBS.iter().any(|h| t.contains(h))
}

/// A question about a device names the device without asking for a verb, so the
/// table goes into the prompt here too — reading costs one round trip only when
/// the device_id is already in front of the model.
fn mentions_device(text: &str) -> bool {
    let t = text.to_lowercase();
    LIGHT_SOLO.iter().any(|h| t.contains(h)) || LIGHT_TARGETS.iter().any(|h| t.contains(h))
}

fn unverified_action_claim(content: &str) -> bool {
    let c = content.to_lowercase();
    // Small models narrate a tool call as stage directions instead of emitting one,
    // so a tool name in prose marks the turn as fabricated.
    if c.contains("device_command") || c.contains("list_devices") || c.contains("tap_id") {
        return true;
    }
    CLAIM_HINTS.iter().any(|h| c.contains(h))
}

fn tools_schema() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "pour",
                "description": "Налить напиток из крана (stub на устройстве).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "tap_id": { "type": "integer", "description": "Номер крана, с 1" },
                        "ml": { "type": "integer", "description": "Объём в мл" }
                    },
                    "required": ["tap_id", "ml"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_devices",
                "description": "Найти устройства аккаунта по названию, части device_id или псевдониму (например «гирлянда»). Пустой запрос — все устройства.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Поисковая фраза или псевдоним" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "device_command",
                "description": "Отправить RPC-команду устройству. Только по прямой просьбе гостя: вопрос о состоянии читается через config-get (его результат содержит текущий config), а не записью, и без просьбы команду не отправляй вовсе. Гирлянда: method \"extension\", params {\"action\":\"config-set\",\"name\":\"garland\",\"config\":{\"mode\":\"effect\",\"effect\":\"off\"}} чтобы выключить, {\"config\":{\"mode\":\"effect\",\"effect\":\"rainbow\",\"brightness\":200}} чтобы включить или сделать ярче. Без \"mode\":\"effect\" устройство остаётся в режиме auto и игнорирует effect. Эффекты: white, warm, red, green, blue, blink, strobe, breathe, chase, comet, scanner, fill, theater, sparkle, fire, rainbow, police, christmas, off. Не используй action \"start\" для просьбы включить свет.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "device_id": { "type": "string", "description": "device_id из list_devices" },
                        "method": { "type": "string", "description": "RPC-метод, для света — \"extension\"" },
                        "params": {
                            "type": "object",
                            "description": "Параметры RPC. Для method \"extension\" обязательны action и name; пустой объект устройство отклоняет.",
                            "properties": {
                                "action": {
                                    "type": "string",
                                    "enum": ["config-set", "config-get", "status", "list", "start", "stop"],
                                    "description": "config-set меняет конфиг света, config-get читает его"
                                },
                                "name": { "type": "string", "description": "Расширение: \"garland\"" },
                                "config": {
                                    "type": "object",
                                    "description": "Новый конфиг для config-set",
                                    "properties": {
                                        "mode": { "type": "string", "enum": ["effect", "auto"] },
                                        "effect": {
                                            "type": "string",
                                            "enum": ["white", "warm", "red", "green", "blue", "blink", "strobe", "breathe", "chase", "comet", "scanner", "fill", "theater", "sparkle", "fire", "rainbow", "police", "christmas", "off"]
                                        },
                                        "brightness": { "type": "integer", "minimum": 0, "maximum": 255 },
                                        "interval_ms": { "type": "integer", "minimum": 20, "maximum": 2000 },
                                        "auto_ms": { "type": "integer", "minimum": 2000, "maximum": 120000 }
                                    }
                                }
                            },
                            "required": ["action", "name"]
                        }
                    },
                    "required": ["device_id", "method", "params"]
                }
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        incomplete_rpc, looks_like_device_action, mentions_device, tools_schema,
        unverified_action_claim,
    };
    use serde_json::json;

    /// A state question has no command verb, but it still has to know which
    /// device_id to read; without the table the model pays for list_devices.
    #[test]
    fn a_question_about_a_device_still_gets_the_table() {
        for phrase in [
            "какой режим у гирлянды?",
            "что там с яркостью",
            "гирлянда горит?",
        ] {
            assert!(mentions_device(phrase), "no table for: {phrase}");
            assert!(
                !looks_like_device_action(phrase),
                "forced a tool for: {phrase}"
            );
        }
    }

    #[test]
    fn stt_misspellings_still_count_as_commands() {
        for phrase in [
            "выключи гирлянду",
            "Ты меня расслышал? Если расслышал, включи Герланду!",
            "сделай погаси герлянду",
            "поставь режим радуга",
            "приглуши подсветку",
        ] {
            assert!(looks_like_device_action(phrase), "missed: {phrase}");
        }
    }

    #[test]
    fn small_talk_is_not_a_command() {
        for phrase in [
            "Виталя привет!",
            "как дела",
            "расскажи про пиво",
            "деталей расскажи мне негдот",
        ] {
            assert!(!looks_like_device_action(phrase), "false trigger: {phrase}");
        }
    }

    #[test]
    fn one_hint_word_alone_is_not_a_command() {
        // Forcing a tool call on these makes the model switch the garland on to answer
        // a sentence that never mentioned it.
        for phrase in [
            "устройство зависло",
            "включая музыку, расскажи про пиво",
            "какой режим у бара сегодня?",
            "что с яркостью вообще?",
            "тут свет мигает, ты заметил?",
        ] {
            assert!(!looks_like_device_action(phrase), "false trigger: {phrase}");
        }
    }

    #[test]
    fn brightness_words_need_no_target() {
        for phrase in ["ярче немного", "потемнее пожалуйста", "приглуши"]
        {
            assert!(looks_like_device_action(phrase), "missed: {phrase}");
        }
    }

    /// Forced decoding over an untyped `params` object produces `{}`, which the
    /// firmware answers with 400 — such a call must never reach the device.
    #[test]
    fn an_action_less_rpc_is_refused() {
        assert!(incomplete_rpc("extension", &json!({})).is_some());
        assert!(incomplete_rpc("extension", &json!({"name": "garland"})).is_some());
        assert!(
            incomplete_rpc(
                "extension",
                &json!({"action": "config-set", "name": "garland"})
            )
            .is_some(),
            "config-set without a config object"
        );
        assert!(incomplete_rpc(
            "extension",
            &json!({"action":"config-set","name":"garland","config":{"mode":"effect","effect":"off"}})
        )
        .is_none());
        assert!(incomplete_rpc(
            "extension",
            &json!({"action": "config-get", "name": "garland"})
        )
        .is_none());
        assert!(
            incomplete_rpc(
                "extension",
                &json!({"action":"config-set","name":"garland","config":{"effect":"rainbow"}})
            )
            .is_some(),
            "an effect without a mode is ignored while the device is in auto"
        );
        assert!(
            incomplete_rpc(
                "extension",
                &json!({"action":"config-set","name":"garland","config":{"brightness":120}})
            )
            .is_none(),
            "brightness alone is a legal write"
        );
    }

    /// `required` inside `params` is what stops a forced call from being answered
    /// with the smallest object that satisfies the schema.
    #[test]
    fn the_rpc_schema_cannot_be_satisfied_by_an_empty_call() {
        let tools = tools_schema();
        let cmd = tools
            .iter()
            .find(|t| t["function"]["name"] == "device_command")
            .expect("device_command tool");
        let required = cmd["function"]["parameters"]["properties"]["params"]["required"]
            .as_array()
            .expect("params.required");
        assert!(required.iter().any(|v| v == "action"));
        assert!(required.iter().any(|v| v == "name"));
    }

    #[test]
    fn completion_claims_are_kept_out_of_history() {
        for reply in [
            "Гирлянда включена на rainbow, яркость 128. Тишина — как всегда.",
            "*вызывает device_command для esp32-s3-garland*",
            "Гирлянда выключена. Светит как в старом пабе.",
        ] {
            assert!(unverified_action_claim(reply), "kept: {reply}");
        }
    }

    /// The bar calls the guest «босс»; without the rule in the prompt the model
    /// drifts back to «друг» after a couple of turns.
    #[test]
    fn the_persona_addresses_the_guest_as_boss() {
        assert!(super::SYSTEM_PROMPT_RU.contains("Обращайся к гостю «босс»"));
    }

    #[test]
    fn persona_chatter_stays_in_history() {
        for reply in [
            "Привет, Виталик! Пиво — как всегда.",
            "Не смог выполнить команду устройства: инструмент не вызван.",
        ] {
            assert!(!unverified_action_claim(reply), "dropped: {reply}");
        }
    }
}
