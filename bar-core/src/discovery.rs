use anyhow::Result;
use serde_json::{json, Value};
use std::time::Duration;

use crate::mqtt::SharedMqtt;

/// Client for the platform's external-plugin discovery contract
/// (`docs/ru/20-external-plugin-discovery.md`).
pub struct DiscoveryClient {
    mqtt: SharedMqtt,
}

impl DiscoveryClient {
    pub fn new(mqtt: SharedMqtt) -> Self {
        Self { mqtt }
    }

    pub async fn list_devices(&self, product_id: &str) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let mut params = json!({ "limit": 200 });
            if !product_id.trim().is_empty() {
                params["product_id"] = json!(product_id.trim());
            }
            if let Some(c) = &cursor {
                params["cursor"] = json!(c);
            }
            let page = self
                .mqtt
                .discovery_call("platform.list_devices", params, Duration::from_secs(5))
                .await?;
            if let Some(arr) = page.get("items").and_then(|v| v.as_array()) {
                items.extend(arr.iter().cloned());
            }
            let has_more = page
                .get("has_more")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !has_more {
                break;
            }
            match page.get("next_cursor").and_then(|v| v.as_str()) {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok(items)
    }

    pub async fn invoke_rpc(
        &self,
        product_id: &str,
        device_id: &str,
        method: &str,
        params: Value,
        wait: bool,
        timeout_ms: u64,
    ) -> Result<Value> {
        let mut req = json!({
            "product_id": product_id,
            "device_id": device_id,
            "method": method,
            "params": params,
            "wait": wait,
        });
        if timeout_ms > 0 {
            req["timeout_ms"] = json!(timeout_ms);
        }
        let wait_timeout = if wait {
            Duration::from_millis(timeout_ms.clamp(1_000, 300_000) + 5_000)
        } else {
            Duration::from_secs(5)
        };
        self.mqtt
            .discovery_call("platform.invoke_rpc", req, wait_timeout)
            .await
    }
}
