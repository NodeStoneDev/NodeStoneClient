// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Event bus: sequence numbers, a replay ring and per-connection queues.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

/// Events kept for `since` replay (docs/daemon.md §3).
pub const RING_CAPACITY: usize = 1000;

#[derive(Debug, Clone)]
pub struct EventRecord {
    pub seq: u64,
    pub topic: String,
    pub data: Value,
}

struct Subscriber {
    client: String,
    tx: UnboundedSender<EventRecord>,
}

struct Inner {
    seq: u64,
    ring: VecDeque<EventRecord>,
    subscribers: HashMap<u64, Subscriber>,
    leases: HashMap<String, usize>,
    next_sub: u64,
}

/// Result of subscribing: the subscription id, events to replay first and the
/// live queue. `resync` is set when `since` fell out of the ring.
pub struct Subscribed {
    pub id: u64,
    pub replay: Vec<EventRecord>,
    pub resync: bool,
    pub live: tokio::sync::mpsc::UnboundedReceiver<EventRecord>,
}

pub struct Bus {
    inner: Mutex<Inner>,
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl Bus {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                seq: 0,
                ring: VecDeque::new(),
                subscribers: HashMap::new(),
                leases: HashMap::new(),
                next_sub: 1,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Publishes one event and returns its sequence number.
    pub fn publish(&self, topic: &str, data: Value) -> u64 {
        let mut inner = self.lock();
        inner.seq += 1;
        let record = EventRecord {
            seq: inner.seq,
            topic: topic.to_string(),
            data,
        };
        inner.ring.push_back(record.clone());
        while inner.ring.len() > RING_CAPACITY {
            inner.ring.pop_front();
        }
        inner
            .subscribers
            .retain(|_, subscriber| subscriber.tx.send(record.clone()).is_ok());
        record.seq
    }

    /// Registers a connection for `client` and prepares its replay.
    pub fn subscribe(&self, client: &str, since: Option<u64>) -> Subscribed {
        let mut inner = self.lock();
        let id = inner.next_sub;
        inner.next_sub += 1;
        let (tx, live) = tokio::sync::mpsc::unbounded_channel();
        inner.subscribers.insert(
            id,
            Subscriber {
                client: client.to_string(),
                tx,
            },
        );
        *inner.leases.entry(client.to_string()).or_insert(0) += 1;
        let mut replay = Vec::new();
        let mut resync = false;
        if let Some(since) = since {
            if since < inner.seq {
                let oldest = inner
                    .ring
                    .front()
                    .map(|event| event.seq)
                    .unwrap_or(inner.seq + 1);
                if since + 1 < oldest {
                    resync = true;
                } else {
                    replay = inner
                        .ring
                        .iter()
                        .filter(|event| event.seq > since)
                        .cloned()
                        .collect();
                }
            }
        }
        Subscribed {
            id,
            replay,
            resync,
            live,
        }
    }

    /// Removes a subscription; returns the client id when this was its last
    /// open connection.
    pub fn unsubscribe(&self, id: u64) -> Option<String> {
        let mut inner = self.lock();
        let subscriber = inner.subscribers.remove(&id)?;
        let gone = match inner.leases.get_mut(&subscriber.client) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => {
                inner.leases.remove(&subscriber.client);
                true
            }
            None => false,
        };
        gone.then_some(subscriber.client)
    }

    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }

    /// Client ids that hold at least one open event stream.
    #[cfg(test)]
    pub fn connected_clients(&self) -> Vec<String> {
        self.lock().leases.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn publishes_sequentially_and_replays_from_ring() {
        let bus = Bus::new();
        assert_eq!(bus.publish("a", json!({"n": 1})), 1);
        assert_eq!(bus.publish("b", json!({"n": 2})), 2);
        let mut sub = bus.subscribe("client-1", Some(1));
        assert!(!sub.resync);
        assert_eq!(sub.replay.len(), 1);
        assert_eq!(sub.replay[0].topic, "b");
        assert_eq!(bus.publish("c", json!({})), 3);
        let live: Vec<_> = std::iter::from_fn(|| sub.live.try_recv().ok()).collect();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].seq, 3);
        assert_eq!(bus.unsubscribe(sub.id).as_deref(), Some("client-1"));
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn stale_since_requests_resync_and_ring_is_bounded() {
        let bus = Bus::new();
        for n in 0..(RING_CAPACITY as u64 + 50) {
            bus.publish("tick", json!({"n": n}));
        }
        let sub = bus.subscribe("c", Some(1));
        assert!(sub.resync);
        assert!(sub.replay.is_empty());
        let fresh = bus.subscribe("c", None);
        assert!(!fresh.resync);
        assert!(fresh.replay.is_empty());
        let current = fresh.replay;
        let _ = current;
    }

    #[test]
    fn lease_lasts_until_last_connection_closes() {
        let bus = Bus::new();
        let a = bus.subscribe("client-a", None);
        let b = bus.subscribe("client-a", None);
        let c = bus.subscribe("client-b", None);
        assert_eq!(bus.unsubscribe(a.id), None);
        assert_eq!(bus.unsubscribe(b.id).as_deref(), Some("client-a"));
        assert_eq!(bus.unsubscribe(c.id).as_deref(), Some("client-b"));
        assert!(bus.connected_clients().is_empty());
    }
}
