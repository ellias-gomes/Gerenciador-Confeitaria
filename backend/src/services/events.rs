use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use tokio::sync::broadcast;

#[derive(Debug, Clone)]
pub struct BroadcastMessage {
    pub team_id: Option<i64>,
    pub payload: String,
}

#[derive(Clone)]
pub struct EventHub {
    tx: broadcast::Sender<BroadcastMessage>,
    counts: Arc<RwLock<HashMap<i64, usize>>>,
}

pub struct ClientGuard {
    team_id: i64,
    counts: Arc<RwLock<HashMap<i64, usize>>>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.counts.write() {
            if let Some(cnt) = map.get_mut(&self.team_id) {
                if *cnt > 1 {
                    *cnt -= 1;
                } else {
                    map.remove(&self.team_id);
                }
            }
        }
    }
}

impl EventHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            tx,
            counts: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn subscribe(&self, team_id: i64) -> (broadcast::Receiver<BroadcastMessage>, ClientGuard) {
        if let Ok(mut map) = self.counts.write() {
            *map.entry(team_id).or_insert(0) += 1;
        }
        let guard = ClientGuard {
            team_id,
            counts: Arc::clone(&self.counts),
        };
        (self.tx.subscribe(), guard)
    }

    pub fn broadcast(&self, resource: &str, action: &str, data: Value, team_id: Option<i64>) {
        let payload = json!({
            "resource": resource,
            "action": action,
            "data": data,
            "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        })
        .to_string();

        let _ = self.tx.send(BroadcastMessage { team_id, payload });
    }

    pub fn get_connected_count(&self, team_id: Option<i64>) -> usize {
        let Ok(map) = self.counts.read() else {
            return 0;
        };
        match team_id {
            None => map.values().sum(),
            Some(tid) => *map.get(&tid).unwrap_or(&0),
        }
    }
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}
