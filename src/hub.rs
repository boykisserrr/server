use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

pub const RECORD_SEPARATOR: char = '\u{1e}';
const MAX_PENDING_PER_PLAYER: usize = 500;

/// Live SignalR hub state: connected sockets, their subscriptions and queued frames.
#[derive(Clone, Default)]
pub struct NotifyHub {
    inner: Arc<Mutex<HubInner>>,
}

#[derive(Default)]
struct HubInner {
    connections: HashMap<String, HubConnection>,
    pending: HashMap<i64, VecDeque<String>>,
}

struct HubConnection {
    player_id: i64,
    subscriptions: HashSet<i64>,
    channels: HashSet<String>,
    tx: mpsc::UnboundedSender<String>,
}

impl NotifyHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(
        &self,
        connection_id: String,
        player_id: i64,
        tx: mpsc::UnboundedSender<String>,
    ) {
        let mut inner = self.inner.lock().await;
        inner.connections.insert(
            connection_id,
            HubConnection {
                player_id,
                subscriptions: HashSet::new(),
                channels: HashSet::new(),
                tx,
            },
        );
    }

    pub async fn unregister(&self, connection_id: &str) {
        self.inner.lock().await.connections.remove(connection_id);
    }

    pub async fn update_channels(
        &self,
        connection_id: &str,
        channels: &[String],
        subscribe: bool,
    ) -> Result<(), &'static str> {
        let mut inner = self.inner.lock().await;
        let Some(conn) = inner.connections.get_mut(connection_id) else {
            return Ok(());
        };
        let mut next = conn.channels.clone();
        for channel in channels {
            if subscribe {
                next.insert(channel.clone());
            } else {
                next.remove(channel);
            }
        }
        if next.len() > 128 {
            return Err("Too many channel subscriptions.");
        }
        conn.channels = next;
        Ok(())
    }

    pub async fn set_subscriptions(
        &self,
        connection_id: &str,
        player_ids: Vec<i64>,
    ) -> Vec<String> {
        let mut inner = self.inner.lock().await;
        if let Some(conn) = inner.connections.get_mut(connection_id) {
            conn.subscriptions = player_ids.iter().copied().collect();
        }
        let mut out = Vec::new();
        for player_id in player_ids {
            if let Some(queue) = inner.pending.remove(&player_id) {
                out.extend(queue);
            }
        }
        out
    }

    pub async fn subscriptions(&self, connection_id: &str) -> Vec<i64> {
        let inner = self.inner.lock().await;
        let mut ids: Vec<i64> = inner
            .connections
            .get(connection_id)
            .map(|conn| conn.subscriptions.iter().copied().collect())
            .unwrap_or_default();
        ids.sort_unstable();
        ids
    }

    pub async fn take_pending(&self, player_id: i64) -> Vec<String> {
        self.inner
            .lock()
            .await
            .pending
            .remove(&player_id)
            .map(Vec::from)
            .unwrap_or_default()
    }

    pub async fn queue_pending(&self, player_id: i64, payload: String) {
        let mut inner = self.inner.lock().await;
        let queue = inner.pending.entry(player_id).or_default();
        queue.push_back(payload);
        while queue.len() > MAX_PENDING_PER_PLAYER {
            queue.pop_front();
        }
    }

    pub async fn deliver_to_player(&self, player_id: i64, payload: &str) -> usize {
        let inner = self.inner.lock().await;
        let frame = notification_frame(payload);
        let mut delivered = 0;
        for conn in inner.connections.values() {
            if conn.player_id == player_id || conn.subscriptions.contains(&player_id) {
                if conn.tx.send(frame.clone()).is_ok() {
                    delivered += 1;
                }
            }
        }
        delivered
    }

    pub async fn broadcast(&self, payload: &str) -> usize {
        let inner = self.inner.lock().await;
        let frame = notification_frame(payload);
        inner
            .connections
            .values()
            .filter(|conn| conn.tx.send(frame.clone()).is_ok())
            .count()
    }

    pub async fn clear_pending(&self, player_id: Option<i64>) -> usize {
        let mut inner = self.inner.lock().await;
        match player_id {
            Some(id) => inner
                .pending
                .remove(&id)
                .map(|queue| queue.len())
                .unwrap_or(0),
            None => {
                let count = inner.pending.values().map(VecDeque::len).sum();
                inner.pending.clear();
                count
            }
        }
    }

    pub async fn inspect(&self) -> Value {
        let inner = self.inner.lock().await;
        let mut connections: Vec<Value> = inner
            .connections
            .iter()
            .map(|(connection_id, conn)| {
                let mut player_ids: Vec<i64> = conn.subscriptions.iter().copied().collect();
                player_ids.sort_unstable();
                json!({
                    "connectionId": connection_id,
                    "live": true,
                    "handshakeDone": true,
                    "playerId": conn.player_id,
                    "playerIds": player_ids,
                })
            })
            .collect();
        connections.sort_by(|a, b| a["connectionId"].as_str().cmp(&b["connectionId"].as_str()));
        let mut pending: Vec<Value> = inner
            .pending
            .iter()
            .map(|(player_id, queue)| {
                json!({
                    "playerId": player_id,
                    "count": queue.len(),
                    "latest": queue.back().cloned().unwrap_or_default(),
                })
            })
            .collect();
        pending.sort_by_key(|value| value["playerId"].as_i64().unwrap_or(0));
        json!({ "connections": connections, "pending": pending })
    }
}

fn record(message: Value) -> String {
    format!("{}{}", message, RECORD_SEPARATOR)
}

pub fn invocation_frame(target: &str, arguments: Value) -> String {
    record(json!({ "type": 1, "target": target, "arguments": arguments }))
}

pub fn notification_frame(payload: &str) -> String {
    record(json!({ "type": 1, "target": "Notification", "arguments": [payload] }))
}

pub fn completion_frame(invocation_id: &str, result: Value) -> String {
    record(json!({ "type": 3, "invocationId": invocation_id, "result": result }))
}

pub fn completion_error_frame(invocation_id: &str, error: &str) -> String {
    record(json!({ "type": 3, "invocationId": invocation_id, "error": error }))
}

pub fn ping_frame() -> String {
    record(json!({ "type": 6 }))
}

/// Build the `Notification` argument: a JSON string `{ Id, Msg }`.
pub fn build_notification_payload(notification_type: &Value, data: &Value) -> String {
    let id = match notification_type {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut msg = serde_json::Map::new();
    if let Some(obj) = data.as_object() {
        for (key, value) in obj {
            if !value.is_null() {
                msg.insert(key.clone(), value.clone());
            }
        }
    }
    json!({ "Id": id, "Msg": Value::Object(msg) }).to_string()
}
