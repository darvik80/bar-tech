use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tracing::info;

use crate::config::DevicesConfig;
use crate::dialog::DeviceController;
use crate::discovery::DiscoveryClient;
use crate::mqtt::SharedMqtt;

fn stem(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .trim_end_matches(|c: char| {
            matches!(
                c,
                'а' | 'я' | 'ы' | 'и' | 'у' | 'ю' | 'е' | 'о' | 'ь' | 'й'
            )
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
}

impl DeviceRegistry {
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
}

#[async_trait]
impl DeviceController for MqttDeviceController {
    async fn list_devices(&self, query: &str) -> Result<String> {
        if self.registry.enabled {
            let items = self
                .discovery
                .list_devices(self.registry.product_id())
                .await?;
            info!(count = items.len(), "discovery list_devices synced");
            self.registry.sync_discovered(&items);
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

    async fn command(&self, device_id: &str, method: &str, params: Value) -> Result<String> {
        let dev = self
            .registry
            .find(device_id)
            .ok_or_else(|| anyhow!("unknown device '{device_id}'; call list_devices first"))?;
        if dev.status == "offline" {
            return Err(anyhow!("device {} is offline", dev.device_id));
        }
        let product_id = if dev.product_id.trim().is_empty() {
            self.registry.product_id().trim().to_string()
        } else {
            dev.product_id.trim().to_string()
        };
        if product_id.is_empty() {
            return Err(anyhow!(
                "product_id missing for device '{}'",
                dev.device_id
            ));
        }
        let res = self
            .discovery
            .invoke_rpc(&product_id, &dev.device_id, method, params, false, 0)
            .await?;
        let request_id = res
            .get("request_id")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let status = res
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        info!(
            device_id = %dev.device_id,
            %method,
            request_id,
            status,
            "device command queued via discovery"
        );
        Ok(format!(
            "command '{method}' queued for {} (request_id={request_id}, status={status})",
            dev.device_id
        ))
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
