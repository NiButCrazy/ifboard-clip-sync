use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::protocol::now_ms;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub plat: String,
    pub last_seen_ms: i64,
    #[serde(default)]
    pub alias: Option<String>,
}

impl DeviceInfo {
    pub fn display_name(&self) -> String {
        match &self.alias {
            Some(a) if !a.trim().is_empty() => a.clone(),
            _ => self.name.clone(),
        }
    }
}

pub struct DeviceRegistry {
    path: PathBuf,
    map: Mutex<HashMap<String, DeviceInfo>>,
}

impl DeviceRegistry {
    pub fn open_default() -> Self {
        let path = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Ifboard")
            .join("devices.json");
        Self::open(path)
    }

    pub fn open(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut map = HashMap::new();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(list) = serde_json::from_str::<Vec<DeviceInfo>>(&text) {
                for d in list {
                    map.insert(d.id.clone(), d);
                }
            }
        }
        Self {
            path,
            map: Mutex::new(map),
        }
    }

    fn save_locked(&self, map: &HashMap<String, DeviceInfo>) {
        let mut list: Vec<DeviceInfo> = map.values().cloned().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        let tmp = self.path.with_extension("json.tmp");
        if let Ok(data) = serde_json::to_vec_pretty(&list) {
            if fs::write(&tmp, data).is_ok() {
                let _ = fs::rename(&tmp, &self.path).or_else(|_| fs::copy(&tmp, &self.path).map(|_| ()));
            }
        }
    }

    pub fn upsert(&self, id: &str, name: &str, plat: &str) {
        if id.is_empty() {
            return;
        }
        let mut map = self.map.lock().expect("devices lock");
        let now = now_ms();
        match map.get_mut(id) {
            Some(d) => {
                if !name.trim().is_empty() {
                    d.name = name.to_string();
                }
                if !plat.trim().is_empty() {
                    d.plat = plat.to_string();
                }
                d.last_seen_ms = now;
            }
            None => {
                map.insert(
                    id.to_string(),
                    DeviceInfo {
                        id: id.to_string(),
                        name: name.to_string(),
                        plat: plat.to_string(),
                        last_seen_ms: now,
                        alias: None,
                    },
                );
            }
        }
        self.save_locked(&map);
    }

    pub fn touch(&self, id: &str) {
        let mut map = self.map.lock().expect("devices lock");
        if let Some(d) = map.get_mut(id) {
            d.last_seen_ms = now_ms();
        }
    }

    pub fn set_alias(&self, id: &str, alias: Option<&str>, fallback_name: &str, plat: &str) {
        if id.is_empty() {
            return;
        }
        let mut map = self.map.lock().expect("devices lock");
        let trimmed = alias.map(|s| s.trim()).unwrap_or("");
        let next_alias = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(40).collect::<String>())
        };
        let d = map.entry(id.to_string()).or_insert_with(|| DeviceInfo {
            id: id.to_string(),
            name: fallback_name.to_string(),
            plat: plat.to_string(),
            last_seen_ms: now_ms(),
            alias: None,
        });
        d.alias = next_alias;
        self.save_locked(&map);
    }

    pub fn remove(&self, id: &str) {
        let mut map = self.map.lock().expect("devices lock");
        map.remove(id);
        self.save_locked(&map);
    }

    pub fn name_of(&self, id: &str) -> Option<String> {
        self.map
            .lock()
            .expect("devices lock")
            .get(id)
            .map(|d| d.display_name())
    }

    pub fn alias_of(&self, id: &str) -> Option<String> {
        self.map
            .lock()
            .expect("devices lock")
            .get(id)
            .and_then(|d| d.alias.as_ref())
            .filter(|a| !a.trim().is_empty())
            .cloned()
    }

    pub fn all(&self) -> Vec<DeviceInfo> {
        self.map
            .lock()
            .expect("devices lock")
            .values()
            .cloned()
            .collect()
    }

    /// 构建 v3 peers 报文 Body JSON（小写字段 id,name,plat,online,seen,hub），供 ver>=2 会话接收
    pub fn peers_json(&self, self_id: &str, self_name: &str, online_ids: &HashSet<String>) -> Vec<u8> {
        let mut entries: Vec<DeviceInfo> = self.all();
        if !entries.iter().any(|e| e.id == self_id) {
            entries.push(DeviceInfo {
                id: self_id.to_string(),
                name: self_name.to_string(),
                plat: "windows".into(),
                last_seen_ms: now_ms(),
                alias: None,
            });
        }
        entries.sort_by(|a, b| {
            let a_self = a.id == self_id;
            let b_self = b.id == self_id;
            b_self
                .cmp(&a_self)
                .then(online_ids.contains(&b.id).cmp(&online_ids.contains(&a.id)))
                .then(b.last_seen_ms.cmp(&a.last_seen_ms))
        });
        let arr: Vec<serde_json::Value> = entries
            .iter()
            .map(|d| {
                serde_json::json!({
                    "id": d.id,
                    "name": d.display_name(),
                    "plat": d.plat,
                    "online": d.id != self_id && online_ids.contains(&d.id),
                    "seen": d.last_seen_ms,
                    "hub": d.id == self_id,
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::Value::Array(arr)).unwrap_or_else(|_| b"[]".to_vec())
    }
}
