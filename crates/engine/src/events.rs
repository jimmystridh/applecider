use cider_ipc::Event;
use std::sync::{Arc, Mutex};

/// Fan-out event bus: every subscriber gets every event. Subscribers whose
/// receiver is dropped are pruned on the next publish.
#[derive(Clone, Default)]
pub struct Bus {
    subscribers: Arc<Mutex<Vec<crossbeam_channel::Sender<Event>>>>,
}

impl Bus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self) -> crossbeam_channel::Receiver<Event> {
        let (tx, rx) = crossbeam_channel::unbounded();
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    pub fn publish(&self, event: Event) {
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|tx| tx.send(event.clone()).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fan_out_and_prune() {
        let bus = Bus::new();
        let a = bus.subscribe();
        let b = bus.subscribe();
        bus.publish(Event::ScanStarted { root_id: 1 });
        assert!(matches!(a.try_recv(), Ok(Event::ScanStarted { root_id: 1 })));
        assert!(matches!(b.try_recv(), Ok(Event::ScanStarted { root_id: 1 })));

        drop(a);
        bus.publish(Event::ScanStarted { root_id: 2 });
        assert!(matches!(b.try_recv(), Ok(Event::ScanStarted { root_id: 2 })));
        assert_eq!(bus.subscribers.lock().unwrap().len(), 1);
    }
}
