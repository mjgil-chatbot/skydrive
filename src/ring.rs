// 0BSD — see LICENSE.
//! §9 in-memory event ring (last N SessionFacts).

use std::collections::VecDeque;

use serde_json::Value;

use crate::api::{FactKind, SessionFact, now_rfc3339};

pub struct Ring {
    cap: usize,
    items: VecDeque<SessionFact>,
    next_seq: u64,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            items: VecDeque::with_capacity(cap.max(1)),
            next_seq: 1,
        }
    }

    pub fn record(
        &mut self,
        kind: FactKind,
        target: Option<String>,
        landed: Option<bool>,
        error: Option<String>,
        observation_id: Option<String>,
        detail: Option<Value>,
    ) -> SessionFact {
        let fact = SessionFact {
            seq: self.next_seq,
            ts: now_rfc3339(),
            kind,
            target,
            landed,
            error,
            observation_id,
            recording_seq: None,
            detail,
        };
        self.next_seq += 1;
        if self.items.len() == self.cap {
            self.items.pop_front();
        }
        self.items.push_back(fact.clone());
        fact
    }

    /// Facts strictly after `seq`, in ascending seq order.
    pub fn after(&self, seq: u64) -> Vec<SessionFact> {
        self.items.iter().filter(|f| f.seq > seq).cloned().collect()
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seqs_are_monotonic() {
        let mut ring = Ring::new(4);
        let a = ring.record(FactKind::Start, None, None, None, None, None);
        let b = ring.record(FactKind::Observe, Some("m1".into()), None, None, None, None);
        assert_eq!(a.seq, 1);
        assert_eq!(b.seq, 2);
        assert_eq!(ring.next_seq(), 3);
    }

    #[test]
    fn ring_drops_oldest_past_capacity() {
        let mut ring = Ring::new(3);
        for _ in 0..5 {
            ring.record(FactKind::Observe, None, None, None, None, None);
        }
        assert_eq!(ring.len(), 3);
        let all = ring.after(0);
        assert_eq!(all.iter().map(|f| f.seq).collect::<Vec<_>>(), vec![3, 4, 5]);
    }

    #[test]
    fn after_filters_by_seq() {
        let mut ring = Ring::new(10);
        for _ in 0..4 {
            ring.record(FactKind::Observe, None, None, None, None, None);
        }
        let tail = ring.after(2);
        assert_eq!(tail.iter().map(|f| f.seq).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(ring.after(4), vec![]);
    }
}
