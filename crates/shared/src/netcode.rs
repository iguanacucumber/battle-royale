//! Prediction bookkeeping, reconciliation, interpolation, lag compensation.
//! Pure logic over `movement::step`; transport (sockets, fake lag) lives in
//! server/client/tools. The netcode subagent owns hardening + tests here.

use crate::movement::{PlayerInput, PlayerState};
use crate::protocol::AckState;
use glam::Vec3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingEntry {
    pub input: PlayerInput,
    pub resulting: PlayerState,
}

/// Client pending-input buffer (cap from Config, default 120).
#[derive(Debug, Clone, Default)]
pub struct PendingBuffer {
    pub entries: Vec<PendingEntry>,
}

impl PendingBuffer {
    pub fn push(&mut self, e: PendingEntry) {
        self.entries.push(e);
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn drop_acked(&mut self, last_seq: u32) {
        self.entries.retain(|e| e.input.seq > last_seq);
    }
    pub fn at_seq(&self, seq: u32) -> Option<&PendingEntry> {
        self.entries.iter().find(|e| e.input.seq == seq)
    }
    /// Last 3 unacked inputs (loss redundancy every packet).
    pub fn last_unacked(&self, acked_seq: u32) -> Vec<PlayerInput> {
        self.entries
            .iter()
            .filter(|e| e.input.seq > acked_seq)
            .rev()
            .take(3)
            .map(|e| e.input)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReconAction {
    /// Error < 0.03 m: ignore.
    Ignore,
    /// 0.03..=1.1 m: replay from server state, visual offset decays 100 ms.
    Replay { visual_offset: Vec3 },
    /// >1.1 m: snap to server state, then replay.
    Snap,
}

pub fn classify_recon_error(dist: f32) -> ReconAction {
    if dist < 0.03 {
        ReconAction::Ignore
    } else if dist <= 1.1 {
        ReconAction::Replay {
            visual_offset: Vec3::ZERO,
        }
    } else {
        ReconAction::Snap
    }
}

/// Reconcile: given pending buffer + server ack, produce (corrected_state,
/// action). Replays unacked inputs from the server state on correction.
pub fn reconcile(
    pending: &mut PendingBuffer,
    ack: &AckState,
    cfg: &crate::config::Config,
    world: &impl crate::world::WorldQuery,
    visual_offset: &mut Vec3,
) -> ReconAction {
    let server_pos = Vec3::new(
        crate::protocol::dequantize_cm(ack.pos_cm[0]),
        crate::protocol::dequantize_cm(ack.pos_cm[1]),
        crate::protocol::dequantize_cm(ack.pos_cm[2]),
    );
    let predicted = pending.at_seq(ack.last_seq).map(|e| e.resulting.pos);
    pending.drop_acked(ack.last_seq);
    let Some(pred) = predicted else {
        // No prediction at that seq (e.g. hard resync): snap authority is
        // handled by caller via Resync event; nothing to replay from.
        return ReconAction::Ignore;
    };
    let err = (pred - server_pos).length();
    let action = classify_recon_error(err);
    match action {
        ReconAction::Ignore => {}
        ReconAction::Replay { .. } | ReconAction::Snap => {
            // Build corrected state from ack, replay unacked inputs.
            let mut s = pending_result_state(pending);
            // Base state reconstructed from ack fields.
            s.pos = server_pos;
            s.vel = Vec3::new(
                crate::protocol::dequantize_vel(ack.vel_q[0]),
                crate::protocol::dequantize_vel(ack.vel_q[1]),
                crate::protocol::dequantize_vel(ack.vel_q[2]),
            );
            s.health = ack.health as f32;
            s.shield = ack.shield as f32;
            s.alive = ack.alive;
            if let ReconAction::Replay { .. } = action {
                *visual_offset = pred - server_pos;
            } else {
                *visual_offset = Vec3::ZERO;
            }
            // Replay in seq order, rewriting predicted results.
            for e in pending.entries.iter_mut() {
                s = crate::movement::step(&s, &e.input, cfg.tick_dt(), world, cfg);
                e.resulting = s;
            }
        }
    }
    action
}

fn pending_result_state(p: &PendingBuffer) -> PlayerState {
    // Placeholder base; caller-visible result is the last replayed entry.
    // Full state reconstruction from AckState lives with the netcode subagent.
    p.entries
        .last()
        .map(|e| e.resulting)
        .unwrap_or_else(|| PlayerState::spawn(Vec3::ZERO, 0.0, &crate::config::Config::default()))
}

/// Remote-player snapshot buffer: render 100 ms in the past, interpolate,
/// extrapolate max 150 ms, then freeze.
#[derive(Debug, Clone)]
pub struct SnapshotBuffer {
    pub samples: Vec<(f32, Vec3, Vec3)>, // (server_time, pos, vel)
}

impl SnapshotBuffer {
    pub fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }
    pub fn push(&mut self, t: f32, pos: Vec3, vel: Vec3) {
        self.samples.push((t, pos, vel));
        self.samples
            .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        // keep ~2 s at 20 Hz
        while self.samples.len() > 40 {
            self.samples.remove(0);
        }
    }
    pub fn sample_at(&self, render_time: f32, interp_delay_s: f32) -> Option<Vec3> {
        if self.samples.is_empty() {
            return None;
        }
        let t = render_time - interp_delay_s;
        if let Some(w) = self.samples.windows(2).find(|w| t >= w[0].0 && t <= w[1].0) {
            let (t0, p0, _) = w[0];
            let (t1, p1, _) = w[1];
            let a = if (t1 - t0) > f32::EPSILON {
                ((t - t0) / (t1 - t0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return Some(p0.lerp(p1, a));
        }
        let last = *self.samples.last().unwrap();
        if t > last.0 {
            let extra = (t - last.0).min(0.150);
            return Some(last.1 + last.2 * extra);
        }
        Some(self.samples[0].1)
    }
}

/// 1 s hitbox history, one sample per tick (plan SHOOTING).
#[derive(Debug, Clone, Default)]
pub struct LagCompHistory {
    pub samples: Vec<(f32, Vec<(u16, Vec3, Vec3)>)>, // (time, [(id, center, half_extents)])
}
impl LagCompHistory {
    pub fn push(&mut self, t: f32, boxes: Vec<(u16, Vec3, Vec3)>) {
        self.samples.push((t, boxes));
        self.samples.retain(|(st, _)| t - *st <= 1.0);
    }
    /// Clamp client render time to max rewind (250 ms default).
    pub fn rewind_time(&self, now: f32, client_render_time: f32, max_rewind_s: f32) -> f32 {
        now - (now - client_render_time).clamp(0.0, max_rewind_s)
    }
    pub fn at(&self, t: f32) -> Option<&Vec<(u16, Vec3, Vec3)>> {
        self.samples
            .iter()
            .rev()
            .find(|(st, _)| *st <= t)
            .map(|(_, b)| b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recon_thresholds() {
        assert_eq!(classify_recon_error(0.01), ReconAction::Ignore);
        assert!(matches!(
            classify_recon_error(0.5),
            ReconAction::Replay { .. }
        ));
        assert_eq!(classify_recon_error(2.0), ReconAction::Snap);
    }
    #[test]
    fn interp_holds_and_extrapolates_capped() {
        let mut b = SnapshotBuffer::new();
        b.push(1.0, Vec3::ZERO, Vec3::X);
        let p = b.sample_at(2.0, 0.1).unwrap(); // 0.9s past -> capped 0.15
        assert!((p.x - 0.15).abs() < 1e-5, "{p}");
    }
}
