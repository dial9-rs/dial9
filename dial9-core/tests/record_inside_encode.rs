//! Recording an event from inside another event's `encode` must not deadlock the thread.
use dial9_core::buffer::MemoryBuffer;
use dial9_core::encoder::{Encodable, ThreadLocalEncoder};
use dial9_core::handle::Dial9Handle;
use dial9_core::recorder::recorder;
use std::time::Duration;

struct Nest(Option<Dial9Handle>);
impl Encodable for Nest {
    fn encode(&self, _: &mut ThreadLocalEncoder<'_>) {
        if let Some(h) = &self.0 {
            h.record_event(Nest(None)); // nested record on the same thread
        }
    }
}

#[test]
fn record_event_inside_encode_does_not_hang() {
    let rec = recorder(MemoryBuffer::new(1 << 20).unwrap()).build();
    let h = rec.handle().clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        h.record_event(Nest(Some(h.clone())));
        tx.send(()).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(2)).is_ok(),
        "BUG: nested record_event inside Encodable::encode hung (thread-local BUFFER mutex re-locked)"
    );
}
