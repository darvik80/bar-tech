use crate::config::MqttConfig;
use anyhow::{anyhow, Context, Result};
use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, QoS};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};
use url::Url;

#[derive(Debug, Clone)]
pub struct MqttEvent {
    pub topic: String,
    pub payload: Value,
}

type DiscoveryPending = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

pub struct MqttPlugin {
    client: AsyncClient,
    cfg: MqttConfig,
    rpc_id: AtomicU64,
    discovery_id: AtomicU64,
    discovery_command_topic: String,
    discovery_reply_topic: String,
    discovery_pending: DiscoveryPending,
}

impl MqttPlugin {
    /// Optionally register with iot-platform (`platform_url` + admin JWT env),
    /// then connect and subscribe to the account rules-bus events.
    pub async fn connect(mut cfg: MqttConfig) -> Result<(Self, mpsc::Receiver<MqttEvent>)> {
        // Registering on the platform rotates mqtt_pass, so only do it on first
        // run when the config has no real credentials yet.
        if cfg.password.is_empty() || cfg.password == "change-me" {
            if let Some(reg) = try_register(&cfg).await? {
                apply_registration(&mut cfg, reg)?;
            }
        } else {
            info!("using yaml mqtt creds (skip auto-register)");
        }

        let slug = cfg.account_slug_resolved()?;
        let events = cfg.events_topic()?;
        let discovery_command_topic = cfg.discovery_command_topic()?;
        let discovery_reply_topic = cfg.discovery_reply_topic()?;
        info!(
            plugin = %cfg.plugin_id,
            account = %slug,
            product = %cfg.product_id,
            user = %cfg.username,
            %events,
            discovery_reply = %discovery_reply_topic,
            "iot-platform external plugin"
        );

        let (host, port) = parse_broker(&cfg.broker)?;
        let mut opts = MqttOptions::new(
            format!("extplg_{}", cfg.plugin_id),
            host,
            port,
        );
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_clean_session(true);
        if !cfg.username.is_empty() {
            opts.set_credentials(&cfg.username, &cfg.password);
        }

        let (client, mut eventloop) = AsyncClient::new(opts, 64);
        client
            .subscribe(&events, QoS::AtLeastOnce)
            .await
            .context("mqtt subscribe")?;
        info!(topic = %events, "mqtt subscribed");
        if discovery_reply_topic != events {
            client
                .subscribe(&discovery_reply_topic, QoS::AtLeastOnce)
                .await
                .context("mqtt subscribe discovery reply")?;
            info!(topic = %discovery_reply_topic, "mqtt subscribed");
        }

        let discovery_pending: DiscoveryPending = Arc::new(Mutex::new(HashMap::new()));
        let pending_task = discovery_pending.clone();
        let reply_topic_task = discovery_reply_topic.clone();
        let (tx, rx) = mpsc::channel(128);
        tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Incoming::Publish(p))) => {
                        let topic = p.topic.clone();
                        if topic == reply_topic_task {
                            match serde_json::from_slice::<Value>(&p.payload) {
                                Ok(reply) => {
                                    if let Some(id) = reply.get("id").and_then(|v| v.as_str()) {
                                        let waiter = pending_task.lock().unwrap().remove(id);
                                        if let Some(waiter) = waiter {
                                            let _ = waiter.send(reply);
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(%topic, error = %e, "bad discovery reply json")
                                }
                            }
                            continue;
                        }
                        match serde_json::from_slice::<Value>(&p.payload) {
                            Ok(payload) => {
                                let _ = tx
                                    .send(MqttEvent {
                                        topic,
                                        payload,
                                    })
                                    .await;
                            }
                            Err(e) => warn!(%topic, error = %e, "bad mqtt json"),
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!(error = %e, "mqtt eventloop error");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });

        Ok((
            Self {
                client,
                cfg,
                rpc_id: AtomicU64::new(1),
                discovery_id: AtomicU64::new(1),
                discovery_command_topic,
                discovery_reply_topic,
                discovery_pending,
            },
            rx,
        ))
    }

    pub async fn publish_command(
        &self,
        device_id: &str,
        method: &str,
        params: Value,
    ) -> Result<()> {
        let id = self.rpc_id.fetch_add(1, Ordering::Relaxed);
        let topic = format!(
            "{}/{}/rpc",
            self.cfg.commands_product_prefix()?,
            device_id
        );
        let body = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.client
            .publish(topic, QoS::AtLeastOnce, false, body.to_string())
            .await
            .context("publish rpc")?;
        Ok(())
    }

    pub async fn publish_attributes(&self, device_id: &str, attrs: Value) -> Result<()> {
        let topic = format!(
            "{}/{}/attributes/desired",
            self.cfg.commands_product_prefix()?,
            device_id
        );
        self.client
            .publish(topic, QoS::AtLeastOnce, false, attrs.to_string())
            .await
            .context("publish attributes")?;
        Ok(())
    }

    /// Publish a `platform.*` discovery request over the rules bus and await
    /// the single correlated reply.
    pub async fn discovery_call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let seq = self.discovery_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("bc-{}-{seq}", std::process::id());
        let (tx, rx) = oneshot::channel();
        self.discovery_pending
            .lock()
            .unwrap()
            .insert(id.clone(), tx);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let body = json!({
            "id": id,
            "method": method,
            "params": params,
            "ts": ts,
        });
        tracing::debug!(
            %method,
            command = %self.discovery_command_topic,
            reply = %self.discovery_reply_topic,
            "discovery call"
        );
        if let Err(e) = self
            .client
            .publish(
                &self.discovery_command_topic,
                QoS::AtLeastOnce,
                false,
                body.to_string(),
            )
            .await
        {
            self.discovery_pending.lock().unwrap().remove(&id);
            return Err(anyhow!("discovery {method}: publish failed: {e}"));
        }
        let reply = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                self.discovery_pending.lock().unwrap().remove(&id);
                return Err(anyhow!("discovery {method}: reply channel closed"));
            }
            Err(_) => {
                self.discovery_pending.lock().unwrap().remove(&id);
                return Err(anyhow!(
                    "discovery {method}: no reply in {}ms",
                    timeout.as_millis()
                ));
            }
        };
        if reply.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(reply.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let code = reply
                .pointer("/error/code")
                .and_then(|v| v.as_str())
                .unwrap_or("error");
            let message = reply
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Err(anyhow!("discovery {method}: {code}: {message}"))
        }
    }

    pub fn product_id(&self) -> &str {
        &self.cfg.product_id
    }

    pub fn config(&self) -> &MqttConfig {
        &self.cfg
    }
}

pub type SharedMqtt = Arc<MqttPlugin>;

#[derive(Debug, Deserialize)]
struct RegisterResponse {
    ok: bool,
    id: String,
    mqtt_user: String,
    mqtt_pass: String,
    mqtt_host: String,
    mqtt_port: u16,
    #[serde(default)]
    rules_bus: String,
}

async fn try_register(cfg: &MqttConfig) -> Result<Option<RegisterResponse>> {
    if cfg.platform_url.is_empty() {
        return Ok(None);
    }
    let token = match std::env::var(&cfg.register_token_env) {
        Ok(t) if !t.is_empty() => t,
        _ => {
            info!(
                env = %cfg.register_token_env,
                "no admin token — skip register, use yaml mqtt creds"
            );
            return Ok(None);
        }
    };

    let url = format!(
        "{}/api/v1/plugins/external",
        cfg.platform_url.trim_end_matches('/')
    );
    let body = json!({
        "id": cfg.plugin_id,
        "name": "bar-core",
        "description": "bar-tech voice bartender (MQTT external plugin)",
    });
    info!(%url, plugin = %cfg.plugin_id, "registering external plugin");

    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .context("register HTTP")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("register failed {status}: {text}"));
    }
    let reg: RegisterResponse = serde_json::from_str(&text).context("register json")?;
    if !reg.ok {
        return Err(anyhow!("register ok=false: {text}"));
    }
    info!(id = %reg.id, user = %reg.mqtt_user, "external plugin registered");
    Ok(Some(reg))
}

fn apply_registration(cfg: &mut MqttConfig, reg: RegisterResponse) -> Result<()> {
    cfg.username = reg.mqtt_user;
    cfg.password = reg.mqtt_pass;
    if !reg.rules_bus.is_empty() {
        cfg.rules_bus = reg.rules_bus;
    }
    cfg.account_slug = crate::config::account_slug_from_user(&cfg.username)?;
    cfg.broker = format!("mqtt://{}:{}", reg.mqtt_host, reg.mqtt_port);
    // Clear overrides so derived topics use new slug/rules_bus.
    cfg.events_subscribe.clear();
    cfg.commands_prefix.clear();
    Ok(())
}

fn parse_broker(broker: &str) -> Result<(String, u16)> {
    let url = if broker.contains("://") {
        Url::parse(broker)?
    } else {
        Url::parse(&format!("mqtt://{broker}"))?
    };
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("broker host missing"))?
        .to_string();
    let port = url.port().unwrap_or(1883);
    Ok((host, port))
}

/// Extract device_id from rules-bus event topics:
/// `{rules_bus}/events/{account_slug}/{product}/{device}/{kind…}`
pub fn device_id_from_topic(topic: &str) -> Option<String> {
    let parts: Vec<&str> = topic.split('/').collect();
    let events_idx = parts.iter().position(|p| *p == "events")?;
    let after = &parts[events_idx + 1..];
    // account / product / device / kind…
    if after.len() >= 4 {
        return Some(after[2].to_string());
    }
    // legacy product / device / kind
    if after.len() >= 3 {
        return Some(after[1].to_string());
    }
    None
}

/// Extract product_id from the same topic shape.
pub fn product_id_from_topic(topic: &str) -> Option<String> {
    let parts: Vec<&str> = topic.split('/').collect();
    let events_idx = parts.iter().position(|p| *p == "events")?;
    let after = &parts[events_idx + 1..];
    if after.len() >= 4 {
        return Some(after[1].to_string());
    }
    if after.len() >= 3 {
        return Some(after[0].to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_device_with_account() {
        let t = "platform/v1/events/main/Main/esp32-s3-ai/event";
        assert_eq!(device_id_from_topic(t).as_deref(), Some("esp32-s3-ai"));
        assert_eq!(product_id_from_topic(t).as_deref(), Some("Main"));
    }

    #[test]
    fn slug_from_user() {
        assert_eq!(
            crate::config::account_slug_from_user("extplg_main_bar-core").unwrap(),
            "main"
        );
    }
}
