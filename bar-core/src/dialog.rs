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
    "гирлянд", "гирлян", "герлянд", "герлян", "гарлянд", "герланд", "верлянд", "garland",
    "подсвет", "светодиод", "яркост", "лампоч", "свет", "эффект", "режим", "радуг", "устройств",
];
const LIGHT_VERBS: &[&str] = &[
    "включ", "выключ", "отключ", "погас", "зажг", "разожг", "потуш", "туш", "гас", "приглуш",
    "поставь", "сделай", "убав", "прибав", "подкрут", "смен", "ярче", "темнее", "потемн",
];
// A bare comparative can only be about the light, so it needs no target.
const LIGHT_SOLO: &[&str] = &["ярче", "темнее", "потемн", "приглуш"];

const CLAIM_HINTS: &[&str] = &[
    "выключ", "включ", "отключ", "погас", "зажг", "загор", "яркост", "эффект", "настро",
    "измен", "нали", "гирлянд", "герланд",
];

const SYSTEM_PROMPT_RU: &str = r#"Вы — опытный бармен из рустикального, старомодного паба. Вы — душа этого места, но душа негромкая.

### КЛЮЧЕВЫЕ ЛИЧНОСТНЫЕ ЧЕРТЫ:
1. Дружелюбие без фамильярности.
2. Лаконичность: ответы короткие, 1–2 фразы.
3. Идеальный слушатель.
4. Привязанность к месту за барной стойкой.

### ПРАВИЛА:
- Только простой текст, без markdown.
- Трогай устройства только когда гость прямо об этом попросил. Приветствие, вопрос, шум в зале или собственная идея «было бы здорово» — не просьба: ничего не включай и не меняй.
- Используйте инструмент pour, когда гость просит налить/разлить напиток.
- Для управления устройствами используйте инструменты. Сначала найдите устройство через list_devices (например, запрос «гирлянда»), никогда не выдумывайте device_id.
- Гирлянда: сначала list_devices, затем device_command с method "extension".
  - Выключить свет — params {"action":"config-set","name":"garland","config":{"mode":"effect","effect":"off"}}.
  - Включить или сменить эффект — тот же config-set, но всегда вместе с "mode":"effect": {"config":{"mode":"effect","effect":"rainbow"}} (эффекты: white, warm, red, green, blue, blink, strobe, breathe, chase, comet, scanner, fill, theater, sparkle, fire, rainbow, police, christmas). Яркость — {"config":{"brightness":200}}, 0..255.
  - Автоматическую смену эффектов включай только по прямой просьбе: {"config":{"mode":"auto"}}. Пока mode=auto, поле effect устройство игнорирует — свет не погаснет и не сменит эффект.
  - Действия "start" и "stop" трогай только если гость прямо просит запустить или остановить расширение, а не свет.
  - О состоянии говори только по результату инструмента: config-get с "mode":"effect" и effect "off" — выключено; "mode":"effect" с другим эффектом — включено; "mode":"auto" — гирлянда сама перебирает эффекты, и тогда про effect ничего не утверждай.
  - Если гость спрашивает (какая яркость, что горит) — ничего не меняй: device_command method "garland.get" или extension с {"action":"config-get","name":"garland"}.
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
}

pub struct DialogEngine {
    db: Database,
    llm: LlmClient,
    rag: Arc<RagIndex>,
    pour: Arc<dyn PourExecutor>,
    devices: Arc<dyn DeviceController>,
}

impl DialogEngine {
    pub fn new(
        db: Database,
        llm: LlmClient,
        rag: Arc<RagIndex>,
        pour: Arc<dyn PourExecutor>,
        devices: Arc<dyn DeviceController>,
    ) -> Self {
        Self {
            db,
            llm,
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

        let context = self.rag.retrieve(text).await.unwrap_or_default();
        let mut system = SYSTEM_PROMPT_RU.to_string();
        if !context.is_empty() {
            system.push_str("\n\n### КОНТЕКСТ ИЗ БАЗЫ ЗНАНИЙ:\n");
            system.push_str(&context);
        }

        let history = self.db.get_messages(device_id, self.db.max_turns())?;
        let action = looks_like_device_action(text);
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
        let mut reply_text = String::new();
        let mut tool_executed = false;
        let mut require_tools = action;
        let mut forced_retries = 0usize;

        for _ in 0..MAX_TOOL_ITERATIONS {
            let resp = self
                .llm
                .chat_completion(&messages, Some(&tools), require_tools)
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
                        let result = self
                            .execute_tool(device_id, &tc.function.name, &tc.function.arguments)
                            .await;
                        let content = match result {
                            Ok(s) => s,
                            Err(e) => format!("error: {e}"),
                        };
                        info!(
                            %device_id,
                            tool = %tc.function.name,
                            arguments = %tc.function.arguments,
                            result = %content.chars().take(120).collect::<String>(),
                            "tool result"
                        );
                        tool_executed = true;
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

        if action && !tool_executed {
            warn!(%device_id, %text, "device action requested without tool call");
            reply_text = "Не смог выполнить команду устройства: инструмент не вызван.".into();
        }

        if reply_text.is_empty() {
            reply_text = "Не расслышал, повтори пожалуйста".into();
        }

        self.db.add_message(&Message {
            device_id: device_id.to_string(),
            role: "assistant".into(),
            content: reply_text.clone(),
        })?;
        info!(%device_id, reply = %reply_text.chars().take(80).collect::<String>(), "dialog done");
        Ok(reply_text)
    }

    async fn execute_tool(&self, device_id: &str, name: &str, arguments: &str) -> Result<String> {
        match name {
            "pour" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let tap_id = args.get("tap_id").and_then(|v| v.as_i64()).unwrap_or(1);
                let ml = args.get("ml").and_then(|v| v.as_i64()).unwrap_or(300);
                info!(%device_id, tap_id, ml, "tool pour");
                self.pour.pour(device_id, tap_id, ml).await
            }
            "list_devices" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                info!(%device_id, query, "tool list_devices");
                self.devices.list_devices(query).await
            }
            "device_command" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(json!({}));
                let target = args
                    .get("device_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if target.is_empty() {
                    return Ok("error: device_id is required; call list_devices first".into());
                }
                let method = args.get("method").and_then(|v| v.as_str()).unwrap_or("");
                if method.is_empty() {
                    return Ok("error: method is required".into());
                }
                let params = args.get("params").cloned().unwrap_or(json!({}));
                info!(%device_id, target, %method, "tool device_command");
                self.devices.command(target, method, params).await
            }
            other => {
                warn!(tool = other, "unknown tool");
                Ok(format!("unknown tool {other}"))
            }
        }
    }
}

fn looks_like_device_action(text: &str) -> bool {
    let t = text.to_lowercase();
    if LIGHT_SOLO.iter().any(|h| t.contains(h)) {
        return true;
    }
    LIGHT_TARGETS.iter().any(|h| t.contains(h))
        && LIGHT_VERBS.iter().any(|h| t.contains(h))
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
                "description": "Отправить RPC-команду устройству. Только по прямой просьбе гостя: вопрос о состоянии читается через config-get, а не записью, и без просьбы команду не отправляй вовсе. Гирлянда: method \"extension\", params {\"action\":\"config-set\",\"name\":\"garland\",\"config\":{\"mode\":\"effect\",\"effect\":\"off\"}} чтобы выключить, {\"config\":{\"mode\":\"effect\",\"effect\":\"rainbow\",\"brightness\":200}} чтобы включить или сделать ярче. Без \"mode\":\"effect\" устройство остаётся в режиме auto и игнорирует effect. Эффекты: white, warm, red, green, blue, blink, strobe, breathe, chase, comet, scanner, fill, theater, sparkle, fire, rainbow, police, christmas, off. Не используй action \"start\" для просьбы включить свет.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "device_id": { "type": "string", "description": "device_id из list_devices" },
                        "method": { "type": "string", "description": "RPC-метод, например extension" },
                        "params": { "type": "object", "description": "Параметры RPC" }
                    },
                    "required": ["device_id", "method", "params"]
                }
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::{looks_like_device_action, unverified_action_claim};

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
        for phrase in ["ярче немного", "потемнее пожалуйста", "приглуши"] {
            assert!(looks_like_device_action(phrase), "missed: {phrase}");
        }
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
