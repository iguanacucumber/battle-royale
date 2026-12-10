//! Test/debug helpers: fake lag queue, bot harness support, .vox import.
//! Owned by the tools subagent; skeleton provides the fake-lag core used by
//! server/client debug overlays.

use std::collections::VecDeque;

/// Deterministic tick-based fake-lag queue wrapped around a transport.
/// Delay/jitter/loss come from Config (data), never wall-clock in sim logic:
/// callers advance with explicit tick numbers.
#[derive(Debug, Clone)]
pub struct LagQueue<T> {
    pub delay_ticks: u32,
    pub queue: VecDeque<(u64, T)>,
}

impl<T> LagQueue<T> {
    pub fn new(delay_ticks: u32) -> Self {
        Self {
            delay_ticks,
            queue: VecDeque::new(),
        }
    }
    pub fn push(&mut self, now_tick: u64, packet: T) {
        self.queue
            .push_back((now_tick + self.delay_ticks as u64, packet));
    }
    /// Pop a packet whose release tick has arrived, if any.
    pub fn poll(&mut self, now_tick: u64) -> Option<T> {
        if self
            .queue
            .front()
            .map(|(t, _)| *t <= now_tick)
            .unwrap_or(false)
        {
            self.queue.pop_front().map(|(_, p)| p)
        } else {
            None
        }
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lag_releases_after_delay() {
        let mut q = LagQueue::new(9); // ~150ms at 60Hz one-way = 9 ticks
        q.push(0, 42u8);
        assert_eq!(q.poll(8), None);
        assert_eq!(q.poll(9), Some(42));
    }
}
