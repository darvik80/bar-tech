use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;
use tracing::{info, warn};

use crate::config::DevicesConfig;
use crate::dialog::DeviceController;
use crate::discovery::DiscoveryClient;
use crate::mqtt::SharedMqtt;

fn stem(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .trim_end_matches(|c: char| {
            matches!(c, 'а' | 'я' | 'ы' | 'и' | 'у' | 'ю' | 'е' | 'о' | 'ь' | 'й')
        })
        .to_string()
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub device_id: String,
    pub product_id: String,
    pub status: String,
    pub name: String,
}

/// Device list synced from platform discovery plus `devices.aliases`.
pub struct DeviceRegistry {
    enabled: bool,
    product_id: String,
    aliases: Vec<(String, String)>,
    devices: RwLock<HashMap<String, DeviceInfo>>,
    last_sync: RwLock<Option<SystemTime>>,
}

/// Discovery is a platform round trip inside the guest's turn, and a device that
/// was there a minute ago is still there; a command against a stale entry fails
/// with a real error and the model then refreshes on its own.
pub const DISCOVERY_TTL_SEC: u64 = 60;

/// Both kinds of call wait for the device. A read needs the value; a write needs
/// to know it landed, because `queued` lets the bar promise a guest a light that
/// the firmware answered `400` to. The bench device answers in under 200 ms.
const RPC_WAIT_TIMEOUT_MS: u64 = 5_000;

/// `config-get`, `garland.get`, `status` — anything that asks rather than writes,
/// which decides how the device's answer is phrased back to the model.
fn is_read(method: &str, params: &Value) -> bool {
    let action = params.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let needle = if action.is_empty() { method } else { action };
    let needle = needle.to_lowercase();
    needle.contains("get") || needle.contains("status") || needle.ends_with("list")
}

impl DeviceRegistry {
    pub fn needs_sync(&self) -> bool {
        if !self.enabled {
            return false;
        }
        match *self.last_sync.read().unwrap() {
            Some(at) => at
                .elapsed()
                .map(|e| e.as_secs() >= DISCOVERY_TTL_SEC)
                .unwrap_or(true),
            None => true,
        }
    }

    pub fn mark_synced(&self) {
        *self.last_sync.write().unwrap() = Some(SystemTime::now());
    }

    pub fn new(cfg: &DevicesConfig, product_id: &str) -> Self {
        let aliases: Vec<(String, String)> = cfg
            .aliases
            .iter()
            .map(|(k, v)| (k.to_lowercase(), v.clone()))
            .collect();
        let mut devices = HashMap::new();
        for (alias, id) in &aliases {
            devices.entry(id.clone()).or_insert_with(|| DeviceInfo {
                device_id: id.clone(),
                product_id: product_id.to_string(),
                status: "unknown".into(),
                name: alias.clone(),
            });
        }
        Self {
            enabled: cfg.enabled,
            product_id: product_id.to_string(),
            aliases,
            devices: RwLock::new(devices),
            last_sync: RwLock::new(None),
        }
    }

    pub fn product_id(&self) -> &str {
        &self.product_id
    }

    /// Merge an authoritative device page from `platform.list_devices`.
    pub fn sync_discovered(&self, items: &[Value]) {
        if !self.enabled {
            return;
        }
        let mut devices = self.devices.write().unwrap();
        for item in items {
            let Some(device_id) = item
                .get("device_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let item_product = item
                .get("product_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let product_id = if item_product.is_empty() {
                self.product_id.clone()
            } else {
                item_product.to_string()
            };
            if !self.product_id.is_empty()
                && !product_id.is_empty()
                && product_id != self.product_id
            {
                continue;
            }
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let enabled = item
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let entry = devices
                .entry(device_id.to_string())
                .or_insert_with(|| DeviceInfo {
                    device_id: device_id.to_string(),
                    product_id: product_id.clone(),
                    status: String::new(),
                    name: String::new(),
                });
            if !product_id.is_empty() {
                entry.product_id = product_id;
            }
            if !name.is_empty() {
                entry.name = name.to_string();
            }
            if !enabled {
                entry.status = "offline".into();
            } else if !status.is_empty() {
                entry.status = status;
            }
        }
    }

    fn alias_target(&self, query: &str) -> Option<&str> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return None;
        }
        let words: Vec<String> = q
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(stem)
            .filter(|w| !w.is_empty())
            .collect();
        self.aliases
            .iter()
            .find(|(k, _)| *k == q)
            .or_else(|| self.aliases.iter().find(|(k, _)| q.contains(k.as_str())))
            .or_else(|| {
                self.aliases.iter().find(|(k, _)| {
                    let ks = stem(k);
                    ks.chars().count() >= 4 && words.iter().any(|w| *w == ks)
                })
            })
            .map(|(_, v)| v.as_str())
    }

    pub fn all(&self) -> Vec<DeviceInfo> {
        if !self.enabled {
            return Vec::new();
        }
        let mut list: Vec<DeviceInfo> = self.devices.read().unwrap().values().cloned().collect();
        list.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        list
    }

    pub fn search(&self, query: &str) -> Vec<DeviceInfo> {
        let all = self.all();
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return all;
        }
        let words: Vec<&str> = q
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let alias_hit = self.alias_target(&q);
        all.into_iter()
            .filter(|d| {
                let id = d.device_id.to_lowercase();
                let name = d.name.to_lowercase();
                alias_hit == Some(d.device_id.as_str())
                    || id.contains(&q)
                    || name.contains(&q)
                    || (!words.is_empty()
                        && words.iter().all(|w| id.contains(w) || name.contains(w)))
            })
            .collect()
    }

    pub fn find(&self, device_id: &str) -> Option<DeviceInfo> {
        if !self.enabled {
            return None;
        }
        let key = device_id.trim();
        let devices = self.devices.read().unwrap();
        if let Some(d) = devices.get(key) {
            return Some(d.clone());
        }
        let lower = key.to_lowercase();
        if let Some(target) = self.alias_target(&lower) {
            if let Some(d) = devices.get(target) {
                return Some(d.clone());
            }
        }
        devices
            .values()
            .find(|d| d.device_id.to_lowercase() == lower)
            .cloned()
    }
}

/// Device RPCs via platform discovery over the MQTT rules bus.
pub struct MqttDeviceController {
    registry: Arc<DeviceRegistry>,
    discovery: DiscoveryClient,
}

impl MqttDeviceController {
    pub fn new(mqtt: SharedMqtt, registry: Arc<DeviceRegistry>) -> Self {
        let discovery = DiscoveryClient::new(mqtt);
        Self {
            registry,
            discovery,
        }
    }

    /// One platform discovery page into the cache; a failed call leaves it as is.
    async fn sync_once(&self) {
        match self
            .discovery
            .list_devices(self.registry.product_id())
            .await
        {
            Ok(items) => {
                info!(count = items.len(), "discovery list_devices synced");
                self.registry.sync_discovered(&items);
                self.registry.mark_synced();
            }
            Err(e) => warn!(error = %e, "discovery failed — keeping the cached table"),
        }
    }
}

#[async_trait]
impl DeviceController for MqttDeviceController {
    async fn list_devices(&self, query: &str) -> Result<String> {
        if self.registry.needs_sync() {
            self.sync_once().await;
        }
        let devices = self.registry.search(query);
        let items: Vec<Value> = devices
            .iter()
            .map(|d| {
                json!({
                    "device_id": d.device_id.as_str(),
                    "product_id": d.product_id.as_str(),
                    "status": d.status.as_str(),
                    "name": d.name.as_str(),
                })
            })
            .collect();
        Ok(json!({ "devices": items }).to_string())
    }

    /// The cached table, so a command for a known device costs one model call
    /// instead of a discovery round plus a `list_devices` tool call.
    async fn catalog(&self) -> Result<String> {
        let lines: Vec<String> = self
            .registry
            .all()
            .iter()
            .take(24)
            .map(|d| {
                let name = if d.name.is_empty() {
                    d.device_id.as_str()
                } else {
                    d.name.as_str()
                };
                let status = if d.status.is_empty() {
                    "unknown"
                } else {
                    d.status.as_str()
                };
                format!("{name} | {} | {status}", d.device_id)
            })
            .collect();
        Ok(lines.join("\n"))
    }

    async fn command(&self, device_id: &str, method: &str, params: Value) -> Result<String> {
        let dev = match self.registry.find(device_id) {
            Some(dev) => dev,
            None => {
                // Inside the cache window a name the table never saw is either a
                // typo or a device that joined after the sync, and only one of
                // those costs a round trip to tell apart.
                if self.registry.enabled {
                    self.sync_once().await;
                }
                self.registry.find(device_id).ok_or_else(|| {
                    anyhow!("unknown device '{device_id}'; call list_devices first")
                })?
            }
        };
        if dev.status == "offline" {
            return Err(anyhow!("device {} is offline", dev.device_id));
        }
        let product_id = if dev.product_id.trim().is_empty() {
            self.registry.product_id().trim().to_string()
        } else {
            dev.product_id.trim().to_string()
        };
        if product_id.is_empty() {
            return Err(anyhow!("product_id missing for device '{}'", dev.device_id));
        }
        let read = is_read(method, &params);
        let res = self
            .discovery
            .invoke_rpc(
                &product_id,
                &dev.device_id,
                method,
                params.clone(),
                true,
                RPC_WAIT_TIMEOUT_MS,
            )
            .await?;
        let request_id = res.get("request_id").and_then(|v| v.as_u64()).unwrap_or(0);
        let status = res
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let code = res.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
        let message = res
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("no answer");
        info!(
            device_id = %dev.device_id,
            %method,
            request_id,
            status,
            code,
            read,
            params = %params,
            "device rpc answered via discovery"
        );
        if read {
            if status == "ok" {
                let data = res.get("data").cloned().unwrap_or(Value::Null);
                return Ok(format!(
                    "'{method}' on {} answered with {data}",
                    dev.device_id
                ));
            }
            return Ok(format!(
                "'{method}' on {} got no answer (status={status}, message={message}) — the state is unknown: say so, guess nothing and write nothing",
                dev.device_id
            ));
        }
        Ok(match status {
            "ok" => format!(
                "'{method}' applied on {} (request_id={request_id})",
                dev.device_id
            ),
            "timeout" => format!(
                "'{method}' reached {} but the device stayed silent for {} ms (request_id={request_id}) — say it may not have applied, do not claim it is done",
                dev.device_id, RPC_WAIT_TIMEOUT_MS
            ),
            other => format!(
                "'{method}' for {} was refused: status={other} code={code} message={message} — nothing changed on the device, tell the guest what the device asked for",
                dev.device_id
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn registry() -> DeviceRegistry {
        let mut aliases = HashMap::new();
        aliases.insert("Гирлянда".into(), "esp32-s3-garland".into());
        DeviceRegistry::new(
            &DevicesConfig {
                enabled: true,
                aliases,
            },
            "Main",
        )
    }

    /// A tool call inside the window is answered from memory: the platform round
    /// trip belongs to the sync, not to the guest's turn.
    #[test]
    fn a_fresh_table_needs_no_platform_call() {
        let reg = registry();
        assert!(reg.needs_sync());
        reg.mark_synced();
        assert!(!reg.needs_sync());
    }

    /// A read has to come back with a value and a write with a verdict; both are
    /// phrased from the device's answer, so `is_read` decides the wording.
    #[test]
    fn reads_and_writes_are_told_apart() {
        assert!(is_read(
            "extension",
            &json!({"action": "config-get", "name": "garland"})
        ));
        assert!(is_read("garland.get", &json!({})));
        assert!(is_read("status", &json!({})));
        assert!(!is_read(
            "extension",
            &json!({"action": "config-set", "config": {"effect": "theater"}})
        ));
        assert!(!is_read("extension", &json!({"action": "start"})));
    }

    #[test]
    fn aliases_seed_registry() {
        let r = registry();
        let found = r.search("гирлянду");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].device_id, "esp32-s3-garland");
        assert_eq!(found[0].status, "unknown");
        assert_eq!(r.find("гирлянда").unwrap().device_id, "esp32-s3-garland");
    }

    #[test]
    fn discovery_sync_updates_name_and_status() {
        let r = registry();
        r.sync_discovered(&[
            json!({
                "product_id": "Main",
                "device_id": "esp32-s3-garland",
                "name": "Гирлянда на ёлке",
                "status": "online"
            }),
            json!({
                "product_id": "Other",
                "device_id": "foreign",
                "status": "online"
            }),
        ]);
        let g = r.find("esp32-s3-garland").unwrap();
        assert_eq!(g.status, "online");
        assert_eq!(g.name, "Гирлянда на ёлке");
        assert_eq!(r.search("гирлянду").len(), 1);
        assert!(r.find("foreign").is_none());
    }
}
