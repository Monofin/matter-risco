//! An accessory model supplied by the application. Pairing and transport remain separate.
use crate::mdns::HapServiceRecord;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, RwLock},
};
use tokio::sync::watch;

pub type Key = (u64, u64);
pub type Event = (Key, Value);
// A single watch lock protects the history. Per-slot pthread mutexes cost
// scarce internal RAM on ESP-IDF even when the payloads live in PSRAM.
const EVENT_CAPACITY: usize = 256;
#[derive(Default)]
struct EventHistory {
    next: u64,
    events: VecDeque<Event>,
}
impl EventHistory {
    fn push(&mut self, event: Event) {
        if self.events.len() == EVENT_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(event);
        self.next = self.next.wrapping_add(1);
    }
}

pub(crate) struct EventReceiver {
    history: watch::Receiver<EventHistory>,
    cursor: u64,
}
impl EventReceiver {
    fn new(history: watch::Receiver<EventHistory>) -> Self {
        let cursor = history.borrow().next;
        Self { history, cursor }
    }

    /// A lagging subscriber must reconnect and read current characteristics.
    pub(crate) async fn recv(&mut self) -> Option<Event> {
        loop {
            {
                let history = self.history.borrow_and_update();
                let pending = history.next.wrapping_sub(self.cursor);
                if pending > history.events.len() as u64 {
                    return None;
                }
                if pending != 0 {
                    let index = history.events.len() - pending as usize;
                    self.cursor = self.cursor.wrapping_add(1);
                    return Some(history.events[index].clone());
                }
            }
            self.history.changed().await.ok()?;
        }
    }
}
#[async_trait]
pub trait Control: Send + Sync {
    /// Return a HAP status code if the accessory cannot complete the operation.
    async fn write(&self, key: Key, value: &Value) -> Result<(), i32>;
}

#[derive(Clone)]
pub struct HapBridge {
    pub service_record: HapServiceRecord,
    schema: Arc<Value>,
    values: Arc<RwLock<BTreeMap<Key, Value>>>,
    metadata: Arc<BTreeMap<Key, Value>>,
    events: watch::Sender<EventHistory>,
    pub(crate) control: Arc<dyn Control>,
}
impl HapBridge {
    pub fn new(
        record: HapServiceRecord,
        schema: Value,
        control: Arc<dyn Control>,
    ) -> Result<Self, &'static str> {
        let mut metadata = BTreeMap::new();
        let mut values = BTreeMap::new();
        for accessory in schema["accessories"]
            .as_array()
            .ok_or("missing accessories")?
        {
            let aid = accessory["aid"].as_u64().ok_or("missing accessory ID")?;
            for s in accessory["services"].as_array().ok_or("missing services")? {
                for c in s["characteristics"]
                    .as_array()
                    .ok_or("missing characteristics")?
                {
                    let key = (aid, c["iid"].as_u64().ok_or("missing characteristic ID")?);
                    if metadata.insert(key, c.clone()).is_some() {
                        return Err("duplicate characteristic");
                    }
                    if let Some(value) = c.get("value") {
                        values.insert(key, value.clone());
                    }
                }
            }
        }
        Ok(Self {
            service_record: record,
            schema: Arc::new(schema),
            values: Arc::new(RwLock::new(values)),
            metadata: Arc::new(metadata),
            events: watch::channel(EventHistory::default()).0,
            control,
        })
    }
    pub fn update(&self, key: Key, value: Value) {
        let mut values = self.values.write().expect("value lock");
        if let Some(old) = values.get_mut(&key) {
            if *old != value {
                *old = value.clone();
                if self.events.receiver_count() != 0 {
                    self.events
                        .send_modify(|history| history.push((key, value)));
                }
            }
        }
    }
    pub(crate) fn subscribe_events(&self) -> EventReceiver {
        EventReceiver::new(self.events.subscribe())
    }
    pub(crate) fn description(&self) -> Value {
        let mut db = (*self.schema).clone();
        let values = self.values.read().expect("value lock");
        for a in db["accessories"].as_array_mut().unwrap() {
            let aid = a["aid"].as_u64().unwrap();
            for s in a["services"].as_array_mut().unwrap() {
                for c in s["characteristics"].as_array_mut().unwrap() {
                    if let Some(v) = values.get(&(aid, c["iid"].as_u64().unwrap())) {
                        c["value"] = v.clone();
                    }
                }
            }
        }
        db
    }
    pub(crate) fn permits(&self, key: Key, permission: &str) -> Result<(), i32> {
        let c = self.metadata.get(&key).ok_or(-70409)?;
        if c["perms"]
            .as_array()
            .is_some_and(|p| p.iter().any(|v| v == permission))
        {
            Ok(())
        } else {
            Err(match permission {
                "pr" => -70405,
                "ev" => -70406,
                _ => -70404,
            })
        }
    }
    pub(crate) fn read(&self, key: Key) -> Result<Value, i32> {
        self.permits(key, "pr")?;
        self.values
            .read()
            .expect("value lock")
            .get(&key)
            .filter(|v| !v.is_null())
            .cloned()
            .ok_or(-70402)
    }
    pub(crate) fn metadata(&self, key: Key) -> Option<&Value> {
        self.metadata.get(&key)
    }
}
pub(crate) fn event_value((aid, iid): Key, value: &Value) -> Value {
    if value.is_null() {
        json!({"aid":aid,"iid":iid,"status":-70402})
    } else {
        json!({"aid":aid,"iid":iid,"value":value})
    }
}

#[cfg(test)]
mod event_history_tests {
    use super::*;
    #[tokio::test]
    async fn subscribers_read_in_order_and_an_overrun_requires_resync() {
        let (sender, _) = watch::channel(EventHistory::default());
        let mut first = EventReceiver::new(sender.subscribe());
        sender.send_modify(|h| h.push(((2, 10), json!(0))));
        let mut second = EventReceiver::new(sender.subscribe());
        for n in 1..=EVENT_CAPACITY {
            sender.send_modify(|h| h.push(((2, 10), json!(n))));
        }
        assert!(first.recv().await.is_none());
        for n in 1..=EVENT_CAPACITY {
            assert_eq!(second.recv().await, Some(((2, 10), json!(n))));
        }
        drop(sender);
        assert!(second.recv().await.is_none());
    }
}
