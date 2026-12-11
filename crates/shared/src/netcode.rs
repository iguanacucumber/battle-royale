//! Prediction bookkeeping, reconciliation, interpolation, lag compensation.
//! Pure logic over `movement::step`; transport (sockets, fake lag) lives in
//! server/client/tools. No sockets, clocks, or RNG here: every time value
//! is passed in by the caller.
//!
//! Contents (plan NETCODE):
//! - [`PendingBuffer`] / [`reconcile`] — client prediction + server ack.
//! - [`ReconStats`] — correction counter / rate for the debug overlay.
//! - [`InputQueue`] — server per-player input queue (seq order, rate limit,
//!   empty-queue repeat, violation flags).
//! - [`SnapshotBuffer`] — remote-player interpolation (100 ms past param).
//! - [`ClockSync`] — ping-median server-clock estimate.
//! - [`LagCompHistory`], [`ray_hits_aabb`], [`ray_hits_player`] — rewind.
//! - [`snapshot_interval_for_distance`] / [`in_interest_range`] — interest.

use crate::movement::{PlayerInput, PlayerState};
use crate::protocol::{AckState, dequantize_yaw, grapple_phase_from_id, move_state_from_id};
use glam::Vec3;
use std::collections::VecDeque;

/// Default pending-input cap (plan RECONCILIATION). [`reconcile`] takes the
/// authoritative value from `Config::pending_cap` (default 120); this
/// constant is for callers without a `Config` at hand.
pub const DEFAULT_PENDING_CAP: usize = 120;
/// Error below this (metres) is ignored.
pub const RECON_IGNORE_M: f32 = 0.03;
/// Error above this (metres) snaps instead of replaying.
pub const RECON_SNAP_M: f32 = 1.1;
/// Remote-render delay default (seconds), passed to
/// [`SnapshotBuffer::sample_at`] by the client.
pub const DEFAULT_INTERP_DELAY_S: f32 = 0.100;
/// Max velocity extrapolation past the newest snapshot (seconds).
pub const MAX_EXTRAPOLATE_S: f32 = 0.150;
/// Snapshot retention cap (~2 s at 20 Hz; plan asks a 1 s buffer, the
/// extra second absorbs jitter bursts / out-of-order arrivals).
pub const MAX_SNAPSHOT_SAMPLES: usize = 40;
/// Lag-comp hitbox history window (seconds).
pub const LAG_COMP_WINDOW_S: f32 = 1.0;
/// Safety cap on lag-comp samples (1 s at 60 Hz is 60; headroom only).
pub const MAX_LAG_COMP_SAMPLES: usize = 120;

// ------------------------------------------------------------- pending buffer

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

// -------------------------------------------------------------- reconciliation

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReconAction {
    /// Error < 0.03 m: ignore.
    Ignore,
    /// 0.03..=1.1 m: replay from server state, visual offset decays 100 ms.
    Replay { visual_offset: Vec3 },
    /// >1.1 m: snap to server state, then replay.
    Snap,
    /// Pending buffer still exceeds `cfg.pending_cap` after dropping acked
    /// inputs (default cap 120): caller must request a hard resync.
    /// `reconcile` performs no replay in this case.
    NeedResync,
}

pub fn classify_recon_error(dist: f32) -> ReconAction {
    if dist < RECON_IGNORE_M {
        ReconAction::Ignore
    } else if dist <= RECON_SNAP_M {
        ReconAction::Replay {
            visual_offset: Vec3::ZERO,
        }
    } else {
        ReconAction::Snap
    }
}

fn ack_pos(ack: &AckState) -> Vec3 {
    Vec3::new(
        crate::protocol::dequantize_cm(ack.pos_cm[0]),
        crate::protocol::dequantize_cm(ack.pos_cm[1]),
        crate::protocol::dequantize_cm(ack.pos_cm[2]),
    )
}

/// Rebuild the authoritative state at the acked seq: start from the
/// client's own predicted state at that seq, then override every field
/// `AckState` carries (pos, vel, health, shield, alive, move_state,
/// grapple phase, yaw).
///
/// Limitation (documented, plan-consistent): `AckState` has no grapple
/// anchor, pull/cooldown timers, pitch, grounded flag, or slide timers,
/// so those are retained from the predicted state. If the server phase
/// is `Attached` but the predicted anchor is stale, replayed ticks pull
/// toward the stale anchor until a richer ack/event corrects it.
fn corrected_base(predicted: &PlayerState, ack: &AckState, server_pos: Vec3) -> PlayerState {
    let mut s = *predicted;
    s.pos = server_pos;
    s.vel = Vec3::new(
        crate::protocol::dequantize_vel(ack.vel_q[0]),
        crate::protocol::dequantize_vel(ack.vel_q[1]),
        crate::protocol::dequantize_vel(ack.vel_q[2]),
    );
    s.health = ack.health as f32;
    s.shield = ack.shield as f32;
    s.alive = ack.alive;
    s.move_state = move_state_from_id(ack.move_state);
    s.grapple.phase = grapple_phase_from_id(ack.grapple_phase);
    s.yaw = dequantize_yaw(ack.yaw_q);
    s
}

/// Reconcile: given pending buffer + server ack, produce the action.
/// On Replay/Snap the unacked inputs are replayed from the corrected
/// base (see [`corrected_base`]) and each entry's `resulting` state is
/// rewritten. `visual_offset` semantics:
/// - Replay: set to `predicted_pos - server_pos` (decays over ~100 ms
///   in the client; smoothing only, simulation corrects instantly).
/// - Snap: zeroed.
/// - Ignore / NeedResync: left untouched.
pub fn reconcile(
    pending: &mut PendingBuffer,
    ack: &AckState,
    cfg: &crate::config::Config,
    world: &impl crate::world::WorldQuery,
    visual_offset: &mut Vec3,
) -> ReconAction {
    let server_pos = ack_pos(ack);
    // Capture before drop_acked removes the acked entry.
    let predicted = pending.at_seq(ack.last_seq).map(|e| e.resulting);
    pending.drop_acked(ack.last_seq);
    if pending.len() > cfg.pending_cap {
        return ReconAction::NeedResync;
    }
    let Some(pred) = predicted else {
        // No prediction at that seq (e.g. hard resync already applied):
        // nothing to replay from; caller handles authority via Resync.
        return ReconAction::Ignore;
    };
    let err = (pred.pos - server_pos).length();
    let action = classify_recon_error(err);
    match action {
        ReconAction::Ignore | ReconAction::NeedResync => action,
        ReconAction::Replay { .. } | ReconAction::Snap => {
            let mut s = corrected_base(&pred, ack, server_pos);
            if matches!(action, ReconAction::Replay { .. }) {
                *visual_offset = pred.pos - server_pos;
            } else {
                *visual_offset = Vec3::ZERO;
            }
            // Replay in seq order, rewriting predicted results.
            pending.entries.sort_by_key(|e| e.input.seq);
            for e in pending.entries.iter_mut() {
                s = crate::movement::step(&s, &e.input, cfg.tick_dt(), world, cfg);
                e.resulting = s;
            }
            action
        }
    }
}

/// Correction counter for the debug overlay (plan: last reconciliation
/// error + corrections per second).
#[derive(Debug, Clone, Default)]
pub struct ReconStats {
    /// Total Replay+Snap corrections recorded.
    pub count: u32,
    /// Error (m) of the most recent recorded reconcile (finite values only).
    pub last_error_m: f32,
    /// Timestamps (caller clock, seconds) of Replay+Snap corrections.
    timestamps: VecDeque<f32>,
}

impl ReconStats {
    pub fn new() -> Self {
        Self::default()
    }
    /// Record one reconcile outcome. Only Replay/Snap increment `count`
    /// and enter the per-second window; every finite `err_m` updates
    /// `last_error_m` (including Ignore/NeedResync outcomes).
    pub fn record(&mut self, err_m: f32, action: ReconAction, now_s: f32) {
        if err_m.is_finite() {
            self.last_error_m = err_m;
        }
        if matches!(action, ReconAction::Replay { .. } | ReconAction::Snap) {
            self.count = self.count.saturating_add(1);
            if now_s.is_finite() {
                self.timestamps.push_back(now_s);
                while let Some(&t) = self.timestamps.front() {
                    if now_s - t > 1.0 {
                        self.timestamps.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }
    }
    /// Corrections in the window `(now_s - 1, now_s]` (a 1 s window, so
    /// the count is also the per-second rate).
    pub fn per_second(&self, now_s: f32) -> f32 {
        if !now_s.is_finite() {
            return 0.0;
        }
        self.timestamps
            .iter()
            .filter(|&&t| t > now_s - 1.0 && t <= now_s)
            .count() as f32
    }
}

/// [`reconcile`] + [`ReconStats::record`]: computes the error against the
/// pre-drop predicted state and records it (when a prediction existed).
pub fn reconcile_with_stats(
    pending: &mut PendingBuffer,
    ack: &AckState,
    cfg: &crate::config::Config,
    world: &impl crate::world::WorldQuery,
    visual_offset: &mut Vec3,
    stats: &mut ReconStats,
    now_s: f32,
) -> ReconAction {
    let pred_pos = pending.at_seq(ack.last_seq).map(|e| e.resulting.pos);
    let action = reconcile(pending, ack, cfg, world, visual_offset);
    if let Some(p) = pred_pos {
        let err = (p - ack_pos(ack)).length();
        stats.record(err, action, now_s);
    }
    action
}

// ----------------------------------------------------------------- InputQueue

/// Max forward seq jump accepted relative to the last accepted seq:
/// `seq - last_accepted > MAX_SEQ_JUMP` is rejected (plan: reject > 60).
pub const MAX_SEQ_JUMP: u32 = 60;
/// Max inputs accepted between two [`InputQueue::next_input`] calls
/// (i.e. per server tick). Rejected inputs are not queued; a
/// well-behaved client re-sends unacked inputs in its next batch.
pub const MAX_ACCEPTED_PER_TICK: u32 = 2;
/// Empty-queue ticks that repeat the last real input before going neutral.
pub const MAX_EMPTY_REPEATS: u32 = 5;
/// Hard cap on queued inputs per player (flood backstop).
pub const MAX_QUEUED_INPUTS: usize = 120;

/// Cumulative violation counters for one player's queue. The server
/// logs/flags these (plan anti-cheat touchpoints: input flooding,
/// impossible seq jumps). Read via [`InputQueue::flags`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputQueueFlags {
    /// Inputs dropped because `seq <= last_accepted_seq` (duplicates,
    /// retransmits of already-queued/processed inputs, tick slots
    /// already consumed by a synthesised repeat/neutral).
    pub duplicate_or_old: u32,
    /// Inputs rejected for a forward jump of more than [`MAX_SEQ_JUMP`].
    pub seq_jumps: u32,
    /// Inputs rejected because more than [`MAX_ACCEPTED_PER_TICK`] were
    /// already accepted this tick.
    pub rate_rejected: u32,
    /// Inputs rejected because the queue already held
    /// [`MAX_QUEUED_INPUTS`] inputs.
    pub queue_full: u32,
}

/// Outcome of one [`InputQueue::push`] call (per-batch tallies; the
/// cumulative totals live in [`InputQueueFlags`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputPushReport {
    pub accepted: u32,
    pub duplicate_or_old: u32,
    pub seq_jumps: u32,
    pub rate_rejected: u32,
    pub queue_full: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickInputSource {
    /// A real client input popped from the queue.
    Queued,
    /// Queue empty: last real input repeated (seq rewritten, see
    /// [`InputQueue::next_input`] contract).
    Repeated,
    /// Queue empty for more than [`MAX_EMPTY_REPEATS`] ticks (or no real
    /// input ever received): synthesised neutral input.
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickInput {
    pub input: PlayerInput,
    pub source: TickInputSource,
}

/// Server-side per-player input queue (plan SERVER). Pure: the server
/// owns the tick loop, calls [`push`](InputQueue::push) whenever a
/// validated batch arrives and [`next_input`](InputQueue::next_input)
/// exactly once per tick, then feeds the result to `movement::step`.
#[derive(Debug, Clone, Default)]
pub struct InputQueue {
    queue: VecDeque<PlayerInput>,
    last_accepted_seq: Option<u32>,
    last_processed_seq: Option<u32>,
    last_real_input: Option<PlayerInput>,
    empty_repeats: u32,
    accepted_this_tick: u32,
    /// Seq source for synthesised ticks before the first real input.
    pre_real_seq: u32,
    flags: InputQueueFlags,
}

impl InputQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer one decoded batch. The batch is sorted by seq, each input
    /// is run through [`PlayerInput::sanitized`], then accepted iff:
    /// `seq > last_accepted_seq` (else duplicate/old), the forward jump
    /// from `last_accepted_seq` is <= [`MAX_SEQ_JUMP`] (the first input
    /// ever seen establishes the baseline unconditionally), fewer than
    /// [`MAX_ACCEPTED_PER_TICK`] inputs were accepted since the last
    /// [`next_input`](Self::next_input) call, and the queue is below
    /// [`MAX_QUEUED_INPUTS`]. Rejections never advance the baseline, so
    /// rate/queue-full-rejected inputs can be accepted on retransmit.
    pub fn push(&mut self, batch: &[PlayerInput]) -> InputPushReport {
        let mut report = InputPushReport::default();
        let mut sorted: Vec<PlayerInput> = batch.to_vec();
        sorted.sort_by_key(|i| i.seq);
        for raw in sorted {
            let input = raw.sanitized();
            if let Some(last) = self.last_accepted_seq {
                if input.seq <= last {
                    report.duplicate_or_old += 1;
                    self.flags.duplicate_or_old = self.flags.duplicate_or_old.saturating_add(1);
                    continue;
                }
                if input.seq - last > MAX_SEQ_JUMP {
                    report.seq_jumps += 1;
                    self.flags.seq_jumps = self.flags.seq_jumps.saturating_add(1);
                    continue;
                }
            }
            if self.accepted_this_tick >= MAX_ACCEPTED_PER_TICK {
                report.rate_rejected += 1;
                self.flags.rate_rejected = self.flags.rate_rejected.saturating_add(1);
                continue;
            }
            if self.queue.len() >= MAX_QUEUED_INPUTS {
                report.queue_full += 1;
                self.flags.queue_full = self.flags.queue_full.saturating_add(1);
                continue;
            }
            self.queue.push_back(input);
            self.last_accepted_seq = Some(input.seq);
            self.accepted_this_tick = self.accepted_this_tick.saturating_add(1);
            report.accepted += 1;
        }
        report
    }

    /// Advance one server tick: pop the oldest queued input, or
    /// synthesise one when the queue is empty. Also resets the
    /// per-tick acceptance budget ([`MAX_ACCEPTED_PER_TICK`]).
    ///
    /// Seq contract for synthesised inputs: the returned input's `seq`
    /// keeps advancing on every empty tick. Once a real input has been
    /// processed, synthesised seqs are `last_processed_seq + 1, +2, ...`
    /// and they become the accepted/processed baseline — a late real
    /// input carrying a consumed seq is then duplicate/old. Before any
    /// real input exists, synthesised neutrals use a local counter
    /// (0, 1, 2, ...) that does NOT establish a baseline, so the first
    /// real seq is accepted whatever its value. The first
    /// [`MAX_EMPTY_REPEATS`] empty ticks repeat the last real input's
    /// fields (with the advancing seq); after that, neutral inputs.
    pub fn next_input(&mut self) -> TickInput {
        self.accepted_this_tick = 0;
        if let Some(input) = self.queue.pop_front() {
            self.last_processed_seq = Some(input.seq);
            self.last_real_input = Some(input);
            self.empty_repeats = 0;
            return TickInput {
                input,
                source: TickInputSource::Queued,
            };
        }
        match self.last_processed_seq {
            Some(last) => {
                let seq = last.wrapping_add(1);
                self.last_processed_seq = Some(seq);
                self.last_accepted_seq = Some(seq);
                let repeated = self.empty_repeats < MAX_EMPTY_REPEATS;
                self.empty_repeats = self.empty_repeats.saturating_add(1);
                if repeated {
                    let mut inp = self
                        .last_real_input
                        .unwrap_or_else(|| PlayerInput::neutral(seq));
                    inp.seq = seq;
                    TickInput {
                        input: inp,
                        source: TickInputSource::Repeated,
                    }
                } else {
                    TickInput {
                        input: PlayerInput::neutral(seq),
                        source: TickInputSource::Neutral,
                    }
                }
            }
            None => {
                let seq = self.pre_real_seq;
                self.pre_real_seq = self.pre_real_seq.wrapping_add(1);
                TickInput {
                    input: PlayerInput::neutral(seq),
                    source: TickInputSource::Neutral,
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn peek(&self) -> Option<&PlayerInput> {
        self.queue.front()
    }
    pub fn flags(&self) -> InputQueueFlags {
        self.flags
    }
    pub fn last_processed_seq(&self) -> Option<u32> {
        self.last_processed_seq
    }
    pub fn last_accepted_seq(&self) -> Option<u32> {
        self.last_accepted_seq
    }
}

// ------------------------------------------------------------- snapshot buffer

/// Remote-player snapshot buffer: render in the past (the caller passes
/// the interp delay, plan default 100 ms), interpolate between the two
/// bracketing samples, extrapolate with the newest velocity for at
/// most [`MAX_EXTRAPOLATE_S`], then freeze at the capped position.
#[derive(Debug, Clone, Default)]
pub struct SnapshotBuffer {
    pub samples: Vec<(f32, Vec3, Vec3)>, // (server_time, pos, vel)
}

impl SnapshotBuffer {
    pub fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }
    /// Insert one sample. Out-of-order arrival is handled: samples are
    /// kept sorted by time, a sample at an existing time (within f32
    /// epsilon) replaces it, non-finite samples are ignored, and the
    /// buffer is capped at [`MAX_SNAPSHOT_SAMPLES`] (oldest dropped).
    pub fn push(&mut self, t: f32, pos: Vec3, vel: Vec3) {
        if !t.is_finite() || !pos.is_finite() || !vel.is_finite() {
            return;
        }
        if let Some(s) = self
            .samples
            .iter_mut()
            .find(|s| (s.0 - t).abs() <= f32::EPSILON)
        {
            s.1 = pos;
            s.2 = vel;
            return;
        }
        self.samples.push((t, pos, vel));
        self.samples
            .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        while self.samples.len() > MAX_SNAPSHOT_SAMPLES {
            self.samples.remove(0);
        }
    }
    /// Position to render at `render_time` (server-clock estimate),
    /// sampled at `render_time - interp_delay_s`. Before the first
    /// sample: clamped to it (no backwards extrapolation). After the
    /// last: extrapolated <= [`MAX_EXTRAPOLATE_S`], then frozen.
    pub fn sample_at(&self, render_time: f32, interp_delay_s: f32) -> Option<Vec3> {
        if self.samples.is_empty() || !render_time.is_finite() || !interp_delay_s.is_finite() {
            return None;
        }
        let t = render_time - interp_delay_s.max(0.0);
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
            let extra = (t - last.0).min(MAX_EXTRAPOLATE_S);
            return Some(last.1 + last.2 * extra);
        }
        Some(self.samples[0].1)
    }
    /// Sample at an exact server time (zero interp delay).
    pub fn sample_at_server_time(&self, t: f32) -> Option<Vec3> {
        self.sample_at(t, 0.0)
    }
    pub fn len(&self) -> usize {
        self.samples.len()
    }
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

// ------------------------------------------------------------------- clock sync

/// Ping clock sync (plan: ping-pong every 2 s — caller-owned cadence —
/// median of the last 5 samples). Pure: caller supplies all timestamps.
#[derive(Debug, Clone, Default)]
pub struct ClockSync {
    offsets: VecDeque<f32>,
    rtts: VecDeque<f32>,
}

const CLOCK_SAMPLES_KEPT: usize = 5;

impl ClockSync {
    pub fn new() -> Self {
        Self::default()
    }
    /// Add one ping sample: client send time, client receive time, and
    /// the server time stamped on the pong (all caller clocks, seconds).
    /// Offset assumes symmetric delay:
    /// `offset = server_t - (send_t + recv_t) / 2`, `rtt = recv_t - send_t`.
    /// Non-finite samples and `recv_t < send_t` are ignored (`false`).
    pub fn add_sample(&mut self, send_t: f32, recv_t: f32, server_t: f32) -> bool {
        if !send_t.is_finite() || !recv_t.is_finite() || !server_t.is_finite() || recv_t < send_t {
            return false;
        }
        let rtt = recv_t - send_t;
        let offset = server_t - (send_t + rtt * 0.5);
        self.offsets.push_back(offset);
        self.rtts.push_back(rtt);
        while self.offsets.len() > CLOCK_SAMPLES_KEPT {
            self.offsets.pop_front();
        }
        while self.rtts.len() > CLOCK_SAMPLES_KEPT {
            self.rtts.pop_front();
        }
        true
    }
    fn median(v: &VecDeque<f32>) -> Option<f32> {
        if v.is_empty() {
            return None;
        }
        let mut s: Vec<f32> = v.iter().copied().collect();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = s.len() / 2;
        if s.len() % 2 == 1 {
            Some(s[mid])
        } else {
            Some((s[mid - 1] + s[mid]) * 0.5)
        }
    }
    /// Median offset estimate (server_clock - client_clock); 0 with no
    /// samples.
    pub fn offset_s(&self) -> f32 {
        Self::median(&self.offsets).unwrap_or(0.0)
    }
    /// Median RTT of the kept samples; 0 with no samples.
    pub fn rtt_s(&self) -> f32 {
        Self::median(&self.rtts).unwrap_or(0.0)
    }
    pub fn has_samples(&self) -> bool {
        !self.offsets.is_empty()
    }
    pub fn sample_count(&self) -> usize {
        self.offsets.len()
    }
    /// Client-clock time → estimated server-clock time.
    pub fn server_time(&self, client_now: f32) -> f32 {
        client_now + self.offset_s()
    }
    /// Server-clock time → estimated client-clock time.
    pub fn client_time(&self, server_t: f32) -> f32 {
        server_t - self.offset_s()
    }
}

// ------------------------------------------------------------------ lag compensation

/// One lag-compensation history sample:
/// `(time, [(id, center, half_extents)])`.
pub type LagCompSample = (f32, Vec<(u16, Vec3, Vec3)>);

/// 1 s hitbox history, one sample per tick (plan SHOOTING).
#[derive(Debug, Clone, Default)]
pub struct LagCompHistory {
    pub samples: Vec<LagCompSample>,
}
impl LagCompHistory {
    pub fn new() -> Self {
        Self::default()
    }
    /// Insert one tick's hitboxes. Samples are kept sorted by time
    /// (out-of-order pushes tolerated), a sample at an existing time
    /// replaces it, non-finite samples are ignored, and anything older
    /// than [`LAG_COMP_WINDOW_S`] before the newest sample is pruned.
    pub fn push(&mut self, t: f32, boxes: Vec<(u16, Vec3, Vec3)>) {
        if !t.is_finite()
            || boxes
                .iter()
                .any(|(_, c, h)| !c.is_finite() || !h.is_finite())
        {
            return;
        }
        // Exact-time dedup only: epsilon-matching would merge a manual
        // t=0.75 sample into the tick sample at 0.75000006, shifting its
        // effective time past a rewind target of exactly 0.75 (observed
        // integration failure in server lag-comp test).
        if let Some(s) = self.samples.iter_mut().find(|s| s.0 == t) {
            s.1 = boxes;
            return;
        }
        self.samples.push((t, boxes));
        self.samples
            .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let newest = self.samples.last().map(|s| s.0).unwrap_or(t);
        self.samples
            .retain(|(st, _)| newest - *st <= LAG_COMP_WINDOW_S);
        while self.samples.len() > MAX_LAG_COMP_SAMPLES {
            self.samples.remove(0);
        }
    }
    /// Clamp client render time to max rewind (250 ms default).
    /// A render time in the future clamps to `now`.
    pub fn rewind_time(&self, now: f32, client_render_time: f32, max_rewind_s: f32) -> f32 {
        now - (now - client_render_time).clamp(0.0, max_rewind_s)
    }
    /// Latest sample at or before `t`; `None` if `t` precedes the first.
    pub fn at(&self, t: f32) -> Option<&Vec<(u16, Vec3, Vec3)>> {
        self.samples
            .iter()
            .rev()
            .find(|(st, _)| *st <= t)
            .map(|(_, b)| b)
    }
    pub fn len(&self) -> usize {
        self.samples.len()
    }
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// Ray vs axis-aligned box (slab method). `dir` need not be normalised;
/// the returned `t` is in units of `dir` (metres when `dir` is unit).
/// Origin inside the box reports `Some(0.0)`; a box behind the ray,
/// a parallel ray outside a slab, zero `dir`, negative half extents,
/// or any non-finite input reports `None`.
pub fn ray_hits_aabb(origin: Vec3, dir: Vec3, center: Vec3, half: Vec3) -> Option<f32> {
    if !origin.is_finite()
        || !dir.is_finite()
        || !center.is_finite()
        || !half.is_finite()
        || half.x < 0.0
        || half.y < 0.0
        || half.z < 0.0
    {
        return None;
    }
    let o = origin.to_array();
    let d = dir.to_array();
    let lo = (center - half).to_array();
    let hi = (center + half).to_array();
    let mut tmin = 0.0f32;
    let mut tmax = f32::INFINITY;
    for i in 0..3 {
        if d[i].abs() <= f32::EPSILON {
            if o[i] < lo[i] || o[i] > hi[i] {
                return None;
            }
        } else {
            let mut t1 = (lo[i] - o[i]) / d[i];
            let mut t2 = (hi[i] - o[i]) / d[i];
            if t1 > t2 {
                std::mem::swap(&mut t1, &mut t2);
            }
            tmin = tmin.max(t1);
            tmax = tmax.min(t2);
            if tmin > tmax {
                return None;
            }
        }
    }
    if dir.length_squared() <= f32::EPSILON {
        return None;
    }
    Some(tmin)
}

/// Body hitbox for a player whose feet are at `pos`:
/// centre `pos + (0, 0.9, 0)`, half extents `(0.35, 0.9, 0.35)`
/// (spans the full 1.8 m capsule height).
pub fn player_body_box(pos: Vec3) -> (Vec3, Vec3) {
    (pos + Vec3::new(0.0, 0.9, 0.0), Vec3::new(0.35, 0.9, 0.35))
}

/// Head hitbox for a player whose feet are at `pos`:
/// centre `pos + (0, 1.62, 0)`, half extents `(0.18, 0.18, 0.18)`.
/// Note the head box lies entirely inside the body box; use
/// [`ray_hits_player`]'s head priority (or test the head box first)
/// instead of closest-hit between the two.
pub fn player_head_box(pos: Vec3) -> (Vec3, Vec3) {
    (pos + Vec3::new(0.0, 1.62, 0.0), Vec3::new(0.18, 0.18, 0.18))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerHit {
    /// Ray parameter of the hit (metres for a unit `dir`).
    pub distance: f32,
    pub head: bool,
}

/// Ray vs a player's head/body boxes. Head priority: any head-box hit
/// is reported as a head hit even where the (containing) body box is
/// entered earlier along the ray.
pub fn ray_hits_player(origin: Vec3, dir: Vec3, feet_pos: Vec3) -> Option<PlayerHit> {
    let (hc, hh) = player_head_box(feet_pos);
    if let Some(distance) = ray_hits_aabb(origin, dir, hc, hh) {
        return Some(PlayerHit {
            distance,
            head: true,
        });
    }
    let (bc, bh) = player_body_box(feet_pos);
    ray_hits_aabb(origin, dir, bc, bh).map(|distance| PlayerHit {
        distance,
        head: false,
    })
}

// ---------------------------------------------------------- interest management

/// ASSUMPTION (plan gives rates but no ranges): near/mid/far cut-offs
/// in metres. Beyond far, players are out of interest entirely.
pub const INTEREST_NEAR_M: f32 = 50.0;
pub const INTEREST_MID_M: f32 = 120.0;
pub const INTEREST_FAR_M: f32 = 250.0;
/// Snapshot interval (server ticks at 60 Hz) for far/off players:
/// effectively never — pair with [`in_interest_range`].
pub const SNAPSHOT_INTERVAL_OFF: u32 = u32::MAX;

/// Snapshot interval in server ticks for a player at `dist_m`:
/// near (<= 50 m) 20 Hz = 3 ticks; mid (<= 120 m) 10 Hz = 6 ticks;
/// far (<= 250 m) 5 Hz = 12 ticks; beyond that
/// [`SNAPSHOT_INTERVAL_OFF`]. Non-finite distances are off; negative
/// distances are treated as 0 (near).
pub fn snapshot_interval_for_distance(dist_m: f32) -> u32 {
    if !dist_m.is_finite() {
        return SNAPSHOT_INTERVAL_OFF;
    }
    let d = dist_m.max(0.0);
    if d <= INTEREST_NEAR_M {
        3 // 60 Hz / 20 Hz
    } else if d <= INTEREST_MID_M {
        6 // 60 Hz / 10 Hz
    } else if d <= INTEREST_FAR_M {
        12 // 60 Hz / 5 Hz
    } else {
        SNAPSHOT_INTERVAL_OFF
    }
}

/// Whether a player at `dist_m` is inside interest range at all
/// (<= [`INTEREST_FAR_M`], finite; negative treated as 0).
pub fn in_interest_range(dist_m: f32) -> bool {
    dist_m.is_finite() && dist_m.max(0.0) <= INTEREST_FAR_M
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{dequantize_cm, move_state_id, quantize_cm, quantize_vel, quantize_yaw};
    use crate::voxel::VoxelGrid;
    use glam::{IVec3, Vec2};

    fn flat_world() -> VoxelGrid {
        let mut g = VoxelGrid::empty(IVec3::new(160, 32, 160));
        // Floor voxels y 0..4 => solid up to y = 1.0 m.
        g.fill_box(IVec3::ZERO, IVec3::new(159, 3, 159), 1);
        g
    }

    fn fwd_input(seq: u32) -> PlayerInput {
        let mut i = PlayerInput::neutral(seq);
        i.move_vec = Vec2::new(0.0, 1.0);
        i.sprint = true;
        i
    }

    fn ack_for(state: &PlayerState, seq: u32, pos_offset: Vec3) -> AckState {
        let p = state.pos + pos_offset;
        AckState {
            last_seq: seq,
            pos_cm: [quantize_cm(p.x), quantize_cm(p.y), quantize_cm(p.z)],
            vel_q: [
                quantize_vel(state.vel.x),
                quantize_vel(state.vel.y),
                quantize_vel(state.vel.z),
            ],
            yaw_q: quantize_yaw(state.yaw),
            move_state: move_state_id(state.move_state),
            grapple_phase: crate::protocol::grapple_phase_id(state.grapple.phase),
            health: state.health as u8,
            shield: state.shield as u8,
            alive: state.alive,
        }
    }

    /// Pending buffer with `n` forward inputs stepped on the flat world.
    fn predicted_pending(n: u32) -> (PendingBuffer, PlayerState) {
        let cfg = crate::config::Config::default();
        let w = flat_world();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut pb = PendingBuffer::default();
        for seq in 1..=n {
            let inp = fwd_input(seq);
            s = crate::movement::step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            pb.push(PendingEntry {
                input: inp,
                resulting: s,
            });
        }
        let first = pb.entries[0].resulting;
        (pb, first)
    }

    // ---------------------------------------------------------- reconcile

    #[test]
    fn recon_thresholds() {
        assert_eq!(classify_recon_error(0.01), ReconAction::Ignore);
        assert_eq!(
            classify_recon_error(0.03),
            ReconAction::Replay {
                visual_offset: Vec3::ZERO
            }
        );
        assert!(matches!(
            classify_recon_error(0.5),
            ReconAction::Replay { .. }
        ));
        assert!(matches!(
            classify_recon_error(1.1),
            ReconAction::Replay { .. }
        ));
        assert_eq!(classify_recon_error(2.0), ReconAction::Snap);
    }

    #[test]
    fn reconcile_ignore_below_3cm() {
        let cfg = crate::config::Config::default();
        let w = flat_world();
        let (mut pb, first) = predicted_pending(3);
        let before: Vec<PlayerState> = pb.entries.iter().map(|e| e.resulting).collect();
        let ack = ack_for(&first, 1, Vec3::new(0.01, 0.0, 0.0));
        // Server pos is within quantization+0.01 of predicted.
        let mut visual = Vec3::new(9.0, 9.0, 9.0);
        let action = reconcile(&mut pb, &ack, &cfg, &w, &mut visual);
        assert_eq!(action, ReconAction::Ignore);
        assert_eq!(
            visual,
            Vec3::new(9.0, 9.0, 9.0),
            "Ignore leaves offset untouched"
        );
        assert_eq!(pb.len(), 2, "acked seq dropped");
        for (e, b) in pb.entries.iter().zip(before.iter().skip(1)) {
            assert_eq!(e.resulting, *b, "Ignore must not rewrite states");
        }
    }

    #[test]
    fn reconcile_replay_mid_error_rewrites_states() {
        let cfg = crate::config::Config::default();
        let w = flat_world();
        let (mut pb, first) = predicted_pending(3);
        let orig_final = pb.entries.last().unwrap().resulting;
        let orig_second = pb.entries[1].resulting;
        let ack = ack_for(&first, 1, Vec3::new(0.5, 0.0, 0.0));
        let server_pos = Vec3::new(
            dequantize_cm(ack.pos_cm[0]),
            dequantize_cm(ack.pos_cm[1]),
            dequantize_cm(ack.pos_cm[2]),
        );
        let mut visual = Vec3::ZERO;
        let action = reconcile(&mut pb, &ack, &cfg, &w, &mut visual);
        assert!(matches!(action, ReconAction::Replay { .. }), "{action:?}");
        // Visual offset = predicted - server on Replay only.
        let expect = first.pos - server_pos;
        assert!((visual - expect).length() < 1e-5, "{visual} vs {expect}");
        assert_eq!(pb.len(), 2);
        assert_ne!(pb.entries[0].resulting, orig_second, "replay rewrites");
        let shifted = (pb.entries.last().unwrap().resulting.pos - orig_final.pos).length();
        assert!(shifted > 0.3, "final state shifted by ~0.5, got {shifted}");
    }

    #[test]
    fn reconcile_snap_large_error_zeroes_visual() {
        let cfg = crate::config::Config::default();
        let w = flat_world();
        let (mut pb, first) = predicted_pending(3);
        let orig_final = pb.entries.last().unwrap().resulting;
        let ack = ack_for(&first, 1, Vec3::new(2.0, 0.0, 0.0));
        let mut visual = Vec3::new(9.0, 9.0, 9.0);
        let action = reconcile(&mut pb, &ack, &cfg, &w, &mut visual);
        assert_eq!(action, ReconAction::Snap);
        assert_eq!(visual, Vec3::ZERO, "Snap zeroes the visual offset");
        let shifted = (pb.entries.last().unwrap().resulting.pos - orig_final.pos).length();
        assert!(shifted > 1.0, "final state snapped ~2 m, got {shifted}");
    }

    #[test]
    fn reconcile_overrides_ack_fields() {
        let cfg = crate::config::Config::default();
        let w = flat_world();
        let (mut pb, first) = predicted_pending(1);
        // One unacked neutral input to replay onto the corrected base.
        let neutral = PlayerInput::neutral(2);
        pb.push(PendingEntry {
            input: neutral,
            resulting: first,
        });
        let mut ack = ack_for(&first, 1, Vec3::new(0.5, 0.0, 0.0));
        ack.health = 42;
        ack.shield = 7;
        ack.alive = true;
        ack.yaw_q = quantize_yaw(std::f32::consts::FRAC_PI_2);
        ack.grapple_phase = 1; // Attached; step() cancels it (not held).
        let mut visual = Vec3::ZERO;
        let action = reconcile(&mut pb, &ack, &cfg, &w, &mut visual);
        assert!(matches!(action, ReconAction::Replay { .. }));
        let s = pb.entries[0].resulting;
        assert_eq!(s.health, 42.0);
        assert_eq!(s.shield, 7.0);
        assert!(
            (s.yaw - std::f32::consts::FRAC_PI_2).abs() < 1e-4,
            "yaw {}",
            s.yaw
        );
        assert_eq!(
            s.grapple.phase,
            crate::movement::GrapplePhase::Cooldown,
            "ack Attached phase was applied, then step cancelled the pull"
        );
    }

    #[test]
    fn reconcile_need_resync_over_cap() {
        let cfg = crate::config::Config::default();
        assert_eq!(cfg.pending_cap, DEFAULT_PENDING_CAP);
        let w = flat_world();
        let spawn = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut pb = PendingBuffer::default();
        for seq in 1..=122u32 {
            pb.push(PendingEntry {
                input: PlayerInput::neutral(seq),
                resulting: spawn,
            });
        }
        let ack = ack_for(&spawn, 1, Vec3::ZERO);
        let mut visual = Vec3::new(9.0, 9.0, 9.0);
        let action = reconcile(&mut pb, &ack, &cfg, &w, &mut visual);
        assert_eq!(action, ReconAction::NeedResync);
        assert_eq!(pb.len(), 121, "acked dropped, no replay past cap");
        assert_eq!(visual, Vec3::new(9.0, 9.0, 9.0));

        // Exactly at cap after the drop: normal classification resumes.
        let mut pb2 = PendingBuffer::default();
        for seq in 1..=121u32 {
            pb2.push(PendingEntry {
                input: PlayerInput::neutral(seq),
                resulting: spawn,
            });
        }
        let action2 = reconcile(&mut pb2, &ack, &cfg, &w, &mut visual);
        assert_eq!(pb2.len(), 120);
        assert_eq!(action2, ReconAction::Ignore);
    }

    #[test]
    fn recon_stats_counts_and_window() {
        let mut st = ReconStats::new();
        assert_eq!(st.count, 0);
        assert_eq!(st.per_second(10.0), 0.0);
        st.record(0.01, ReconAction::Ignore, 0.2);
        assert_eq!(st.count, 0, "Ignore is not a correction");
        assert!((st.last_error_m - 0.01).abs() < 1e-6);
        st.record(
            0.5,
            ReconAction::Replay {
                visual_offset: Vec3::ZERO,
            },
            0.2,
        );
        st.record(2.0, ReconAction::Snap, 0.5);
        st.record(9.0, ReconAction::NeedResync, 0.9);
        assert_eq!(st.count, 2);
        assert!((st.last_error_m - 9.0).abs() < 1e-6);
        assert_eq!(st.per_second(0.5), 2.0);
        assert_eq!(st.per_second(1.1), 2.0, "window (0.1, 1.1] holds both");
        assert_eq!(st.per_second(1.6), 0.0, "window (0.6, 1.6] holds neither");
        st.record(
            0.4,
            ReconAction::Replay {
                visual_offset: Vec3::ZERO,
            },
            1.5,
        );
        assert_eq!(st.per_second(1.6), 1.0);
        assert_eq!(st.count, 3);
    }

    #[test]
    fn reconcile_with_stats_records() {
        let cfg = crate::config::Config::default();
        let w = flat_world();
        let (mut pb, first) = predicted_pending(2);
        let ack = ack_for(&first, 1, Vec3::new(0.5, 0.0, 0.0));
        let mut visual = Vec3::ZERO;
        let mut stats = ReconStats::new();
        let action = reconcile_with_stats(&mut pb, &ack, &cfg, &w, &mut visual, &mut stats, 3.0);
        assert!(matches!(action, ReconAction::Replay { .. }));
        assert_eq!(stats.count, 1);
        assert!(
            (stats.last_error_m - 0.5).abs() < 0.01,
            "{}",
            stats.last_error_m
        );
        assert_eq!(stats.per_second(3.0), 1.0);
        assert_eq!(stats.per_second(4.5), 0.0);
    }

    // ------------------------------------------------------------ InputQueue

    #[test]
    fn input_queue_orders_and_sanitizes() {
        let mut q = InputQueue::new();
        // Out-of-order batch is sorted; wild values are sanitized.
        let mut a = fwd_input(2);
        a.move_vec = Vec2::new(5.0, -5.0);
        let report = q.push(&[a, fwd_input(1)]);
        assert_eq!(report.accepted, 2);
        let t1 = q.next_input();
        assert_eq!(t1.source, TickInputSource::Queued);
        assert_eq!(t1.input.seq, 1);
        let t2 = q.next_input();
        assert_eq!(t2.input.seq, 2);
        assert_eq!(t2.input.move_vec, Vec2::new(1.0, -1.0), "sanitized");
        assert_eq!(q.last_processed_seq(), Some(2));
    }

    #[test]
    fn input_queue_ignores_dup_and_old() {
        let mut q = InputQueue::new();
        assert_eq!(q.push(&[fwd_input(1), fwd_input(2)]).accepted, 2);
        assert_eq!(q.next_input().input.seq, 1);
        // Retransmit after a tick: 1 and 2 are dup/old, 3 is new.
        let report = q.push(&[fwd_input(1), fwd_input(2), fwd_input(3)]);
        assert_eq!(report.accepted, 1);
        assert_eq!(report.duplicate_or_old, 2);
        assert_eq!(q.flags().duplicate_or_old, 2);
        assert_eq!(q.next_input().input.seq, 2);
        assert_eq!(q.next_input().input.seq, 3);
    }

    #[test]
    fn input_queue_seq_jump_boundary() {
        // Jump of exactly 60 accepted.
        let mut q = InputQueue::new();
        q.push(&[fwd_input(10)]);
        assert_eq!(q.next_input().input.seq, 10);
        let r = q.push(&[fwd_input(70)]);
        assert_eq!(r.accepted, 1, "70 - 10 = 60 is not a jump violation");
        assert_eq!(q.flags().seq_jumps, 0);
        // Jump of 61 rejected, baseline unchanged.
        let mut q2 = InputQueue::new();
        q2.push(&[fwd_input(10)]);
        q2.next_input();
        let r2 = q2.push(&[fwd_input(71)]);
        assert_eq!(r2.accepted, 0);
        assert_eq!(r2.seq_jumps, 1);
        assert_eq!(q2.flags().seq_jumps, 1);
        assert_eq!(q2.last_accepted_seq(), Some(10));
        assert!(q2.is_empty());
        // First-ever seq establishes the baseline with no jump check.
        let mut q3 = InputQueue::new();
        assert_eq!(q3.push(&[fwd_input(1000)]).accepted, 1);
    }

    #[test]
    fn input_queue_max_two_accepted_per_tick() {
        let mut q = InputQueue::new();
        let r = q.push(&[fwd_input(1), fwd_input(2), fwd_input(3), fwd_input(4)]);
        assert_eq!(r.accepted, 2);
        assert_eq!(r.rate_rejected, 2);
        assert_eq!(q.flags().rate_rejected, 2);
        assert_eq!(q.last_accepted_seq(), Some(2), "rejected seqs not consumed");
        // After the tick advances, retransmitted 3 and 4 are accepted.
        assert_eq!(q.next_input().input.seq, 1);
        let r2 = q.push(&[fwd_input(3), fwd_input(4)]);
        assert_eq!(r2.accepted, 2);
        assert_eq!(q.next_input().input.seq, 2);
        assert_eq!(q.next_input().input.seq, 3);
        assert_eq!(q.next_input().input.seq, 4);
    }

    #[test]
    fn input_queue_empty_repeats_five_then_neutral() {
        let mut q = InputQueue::new();
        q.push(&[fwd_input(1)]);
        let t = q.next_input();
        assert_eq!(t.source, TickInputSource::Queued);
        for expect_seq in 2..=6u32 {
            let t = q.next_input();
            assert_eq!(t.source, TickInputSource::Repeated, "seq {expect_seq}");
            assert_eq!(t.input.seq, expect_seq, "seq keeps advancing");
            assert_eq!(t.input.move_vec, Vec2::new(0.0, 1.0), "fields repeated");
            assert!(t.input.sprint);
        }
        let t = q.next_input();
        assert_eq!(t.source, TickInputSource::Neutral);
        assert_eq!(t.input.seq, 7);
        assert_eq!(t.input.move_vec, Vec2::ZERO);
        let t = q.next_input();
        assert_eq!(t.source, TickInputSource::Neutral);
        assert_eq!(t.input.seq, 8);
        // A late real input in a consumed slot is dup/old.
        let r = q.push(&[fwd_input(8), fwd_input(9)]);
        assert_eq!(r.duplicate_or_old, 1);
        assert_eq!(r.accepted, 1);
        assert_eq!(q.next_input().input.seq, 9);
    }

    #[test]
    fn input_queue_empty_before_first_real_input() {
        let mut q = InputQueue::new();
        let t = q.next_input();
        assert_eq!(t.source, TickInputSource::Neutral);
        assert_eq!(t.input.seq, 0);
        assert_eq!(q.next_input().input.seq, 1);
        assert_eq!(q.last_processed_seq(), None, "no baseline established");
        // First real seq is accepted whatever its value.
        assert_eq!(q.push(&[fwd_input(1)]).accepted, 1);
        let t = q.next_input();
        assert_eq!(t.source, TickInputSource::Queued);
        assert_eq!(t.input.seq, 1);
    }

    // --------------------------------------------------------- SnapshotBuffer

    #[test]
    fn snapshot_interp_and_delay_param() {
        let mut b = SnapshotBuffer::new();
        assert!(b.sample_at(1.0, 0.1).is_none());
        b.push(1.0, Vec3::ZERO, Vec3::X);
        b.push(1.1, Vec3::new(10.0, 0.0, 0.0), Vec3::X);
        // Render 1.15 with 100 ms delay -> t=1.05, halfway.
        let p = b.sample_at(1.15, DEFAULT_INTERP_DELAY_S).unwrap();
        assert!((p.x - 5.0).abs() < 1e-5, "{p}");
        // Zero delay renders at the newest sample exactly.
        let p0 = b.sample_at(1.1, 0.0).unwrap();
        assert!((p0.x - 10.0).abs() < 1e-6);
        // Before the first sample: clamp to oldest, no back-extrapolation.
        let early = b.sample_at(0.5, 0.0).unwrap();
        assert_eq!(early, Vec3::ZERO);
    }

    #[test]
    fn snapshot_extrapolates_then_freezes() {
        let mut b = SnapshotBuffer::new();
        b.push(1.0, Vec3::ZERO, Vec3::new(2.0, 0.0, 0.0));
        // 100 ms past last (<=150 ms): extrapolated by vel * 0.1.
        let p = b.sample_at(1.0 + 0.1, 0.0).unwrap();
        assert!((p.x - 0.2).abs() < 1e-6, "{p}");
        // 900 ms past last: capped at 150 ms of extrapolation, then frozen.
        let frozen = b.sample_at(1.9, 0.0).unwrap();
        assert!((frozen.x - 0.3).abs() < 1e-6, "{frozen}");
        let still = b.sample_at(5.0, 0.0).unwrap();
        assert_eq!(still, frozen);
    }

    #[test]
    fn snapshot_out_of_order_dedup_and_cap() {
        let mut b = SnapshotBuffer::new();
        b.push(1.2, Vec3::new(12.0, 0.0, 0.0), Vec3::ZERO);
        b.push(1.0, Vec3::ZERO, Vec3::ZERO);
        b.push(1.1, Vec3::new(10.0, 0.0, 0.0), Vec3::ZERO);
        assert_eq!(b.len(), 3);
        let times: Vec<f32> = b.samples.iter().map(|s| s.0).collect();
        assert_eq!(times, vec![1.0, 1.1, 1.2], "kept sorted");
        // Same-time push replaces rather than duplicates.
        b.push(1.1, Vec3::new(99.0, 0.0, 0.0), Vec3::ZERO);
        assert_eq!(b.len(), 3);
        assert!((b.sample_at_server_time(1.1).unwrap().x - 99.0).abs() < 1e-6);
        // Cap: oldest dropped beyond MAX_SNAPSHOT_SAMPLES.
        for i in 0..100 {
            b.push(
                2.0 + i as f32 * 0.05,
                Vec3::new(i as f32, 0.0, 0.0),
                Vec3::ZERO,
            );
        }
        assert_eq!(b.len(), MAX_SNAPSHOT_SAMPLES);
    }

    #[test]
    fn snapshot_interp_delay_exact_sample_and_clamps_before_first() {
        let cfg = crate::config::Config::default();
        let interp_s = cfg.interp_delay_ms / 1000.0;
        let tick_dt = cfg.tick_dt();
        let mut b = SnapshotBuffer::new();
        // First sample carries a velocity so backward extrapolation, if it
        // existed, would move the result visibly negative; the code instead
        // clamps to the first position (netcode.rs sample_at).
        b.push(0.0, Vec3::ZERO, Vec3::X);
        b.push(interp_s, Vec3::new(10.0, 0.0, 0.0), Vec3::ZERO);
        // Render time exactly one interp delay past a sample lands sampled
        // time exactly on that sample, at both ends of the window.
        let at_first = b.sample_at(interp_s, interp_s).unwrap();
        assert_eq!(at_first, Vec3::ZERO, "delay lands exactly on first sample");
        let at_last = b.sample_at(interp_s + interp_s, interp_s).unwrap();
        assert_eq!(
            at_last,
            Vec3::new(10.0, 0.0, 0.0),
            "delay lands exactly on last sample"
        );
        // One tick earlier: sampled time is one tick before the first
        // sample, so it clamps to the first position (no extrapolation).
        let before_first = b.sample_at(interp_s - tick_dt, interp_s).unwrap();
        assert!(
            before_first.length() < 1e-4,
            "one tick before first clamps to it, got {before_first}"
        );
        // A negative interp delay is clamped to zero (.max(0.0)): sampling
        // at the midpoint time returns the midpoint position.
        let mid = b.sample_at(interp_s * 0.5, -interp_s).unwrap();
        assert_eq!(mid, Vec3::new(5.0, 0.0, 0.0));
    }

    // --------------------------------------------------------------- ClockSync

    #[test]
    fn clock_sync_median_of_five_with_outlier() {
        let mut c = ClockSync::new();
        assert_eq!(c.offset_s(), 0.0);
        assert!(!c.has_samples());
        // Symmetric 200 ms RTT, server clock +10 s.
        assert!(c.add_sample(0.0, 0.2, 10.1));
        assert!((c.offset_s() - 10.0).abs() < 1e-6);
        assert!((c.rtt_s() - 0.2).abs() < 1e-6);
        assert!((c.server_time(5.0) - 15.0).abs() < 1e-6);
        assert!((c.client_time(15.0) - 5.0).abs() < 1e-6);
        // Four more samples, one wild outlier (offset 20): median stays 10.
        for i in 1..=3 {
            assert!(c.add_sample(i as f32, i as f32 + 0.2, i as f32 + 10.1));
        }
        assert!(c.add_sample(4.0, 4.2, 24.1));
        assert_eq!(c.sample_count(), 5);
        assert!((c.offset_s() - 10.0).abs() < 1e-5, "{}", c.offset_s());
        // A sixth sample pushes the oldest out; last five still median 10.
        assert!(c.add_sample(5.0, 5.2, 25.1));
        assert_eq!(c.sample_count(), 5);
        assert!((c.offset_s() - 10.0).abs() < 1e-5, "{}", c.offset_s());
    }

    #[test]
    fn clock_sync_even_median_and_invalid_samples() {
        let mut c = ClockSync::new();
        assert!(!c.add_sample(1.0, 0.5, 10.0), "recv before send ignored");
        assert!(!c.add_sample(f32::NAN, 1.0, 10.0));
        assert!(!c.has_samples());
        assert!(c.add_sample(0.0, 0.0, 10.0)); // offset 10, rtt 0
        assert!(c.add_sample(0.0, 0.0, 12.0)); // offset 12
        assert!((c.offset_s() - 11.0).abs() < 1e-6, "even median averages");
    }

    // ------------------------------------------------------------ LagCompHistory

    #[test]
    fn lag_comp_prunes_to_one_second_and_replaces() {
        let mut h = LagCompHistory::new();
        let box1 = vec![(1u16, Vec3::ZERO, Vec3::ONE)];
        h.push(0.0, box1.clone());
        h.push(0.5, box1.clone());
        h.push(1.01, box1.clone());
        // 0.0 is >1 s older than the newest (1.01): pruned.
        assert_eq!(h.len(), 2);
        assert!(h.at(0.4).is_none(), "before first kept sample");
        assert_eq!(h.at(0.5).unwrap(), &box1);
        assert_eq!(h.at(0.99).unwrap(), &box1);
        // Same-time push replaces.
        let box2 = vec![(2u16, Vec3::X, Vec3::ONE)];
        h.push(0.5, box2.clone());
        assert_eq!(h.at(0.5).unwrap(), &box2);
        assert_eq!(h.len(), 2);
    }

    #[test]
    fn lag_comp_rewind_clamps_late_shot() {
        let h = LagCompHistory::default();
        // 400 ms late clamped to the 250 ms max rewind.
        let t = h.rewind_time(10.0, 9.6, 0.250);
        assert!((t - 9.75).abs() < 1e-6, "{t}");
        // Within the cap: untouched.
        assert!((h.rewind_time(10.0, 9.9, 0.250) - 9.9).abs() < 1e-6);
        // Future render time clamps to now.
        assert!((h.rewind_time(10.0, 10.5, 0.250) - 10.0).abs() < 1e-6);
    }

    #[test]
    fn lag_comp_rewind_exact_max_and_one_tick_beyond() {
        let cfg = crate::config::Config::default();
        let tick_dt = cfg.tick_dt();
        let max_rewind_s = cfg.max_rewind_ms / 1000.0;
        let now = 10.0;
        let boundary_t = now - max_rewind_s;
        let older_t = boundary_t - tick_dt;
        let older_box = vec![(7u16, Vec3::new(1.0, 0.0, 0.0), Vec3::ONE)];
        let boundary_box = vec![(7u16, Vec3::new(2.0, 0.0, 0.0), Vec3::ONE)];
        let now_box = vec![(7u16, Vec3::new(3.0, 0.0, 0.0), Vec3::ONE)];
        let mut h = LagCompHistory::new();
        h.push(older_t, older_box.clone());
        h.push(boundary_t, boundary_box.clone());
        h.push(now, now_box);
        assert_eq!(h.len(), 3);

        // Exactly max_rewind old: the clamp leaves the time untouched and
        // at() (latest sample at or before t) returns the boundary sample.
        let exact = h.rewind_time(now, boundary_t, max_rewind_s);
        assert_eq!(exact, boundary_t, "exactly at max rewind is not clamped");
        assert_eq!(h.at(exact).unwrap(), &boundary_box);

        // One tick beyond max_rewind: clamped back to the boundary time,
        // so it still selects the boundary sample even though the older
        // sample is retained in the 1 s history.
        let beyond_render = boundary_t - tick_dt;
        let clamped = h.rewind_time(now, beyond_render, max_rewind_s);
        assert_eq!(clamped, boundary_t, "one tick beyond clamps to boundary");
        assert_eq!(
            h.at(clamped).unwrap(),
            &boundary_box,
            "clamped rewind selects the boundary sample, not the older one"
        );
        // The older sample is reachable only without the clamp.
        assert_eq!(h.at(beyond_render).unwrap(), &older_box);
    }

    #[test]
    fn lag_comp_prune_exact_window_and_one_tick_beyond() {
        let cfg = crate::config::Config::default();
        let tick_dt = cfg.tick_dt();
        let oldest_box = vec![(1u16, Vec3::new(1.0, 0.0, 0.0), Vec3::ONE)];
        let boundary_box = vec![(1u16, Vec3::new(2.0, 0.0, 0.0), Vec3::ONE)];
        let newest_box = vec![(1u16, Vec3::new(3.0, 0.0, 0.0), Vec3::ONE)];
        let mut h = LagCompHistory::new();
        h.push(0.0, oldest_box.clone());
        // Newest is exactly LAG_COMP_WINDOW_S past the oldest: the retain
        // predicate is `newest - st <= window` (inclusive), so it stays.
        h.push(LAG_COMP_WINDOW_S, boundary_box.clone());
        assert_eq!(h.len(), 2, "sample exactly one window old is retained");
        assert_eq!(h.at(0.0).unwrap(), &oldest_box);
        assert_eq!(h.samples[0].0, 0.0);

        // One tick beyond the window: the oldest is pruned, the sample
        // that was exactly on the boundary is now one tick old and stays.
        h.push(LAG_COMP_WINDOW_S + tick_dt, newest_box.clone());
        assert_eq!(h.len(), 2, "sample one tick past the window is pruned");
        assert_eq!(h.samples[0].0, LAG_COMP_WINDOW_S);
        assert!(h.at(0.0).is_none(), "pruned sample no longer selectable");
        assert_eq!(h.at(LAG_COMP_WINDOW_S).unwrap(), &boundary_box);
        assert_eq!(h.at(LAG_COMP_WINDOW_S + tick_dt).unwrap(), &newest_box);
    }

    #[test]
    fn lag_comp_cap_evicts_oldest_on_121st_push() {
        // Spacing keeps the whole run inside the 1 s window (span 0.5 s),
        // isolating the MAX_LAG_COMP_SAMPLES cap from the time prune.
        let step = LAG_COMP_WINDOW_S / (2.0 * MAX_LAG_COMP_SAMPLES as f32);
        let mk_box = |i: usize| vec![(1u16, Vec3::new(i as f32, 0.0, 0.0), Vec3::ONE)];
        let mut h = LagCompHistory::new();
        for i in 0..MAX_LAG_COMP_SAMPLES {
            h.push(i as f32 * step, mk_box(i));
        }
        assert_eq!(h.len(), MAX_LAG_COMP_SAMPLES);
        assert_eq!(h.at(0.0).unwrap(), &mk_box(0));

        // 121st push evicts the oldest to hold the cap.
        h.push(
            MAX_LAG_COMP_SAMPLES as f32 * step,
            mk_box(MAX_LAG_COMP_SAMPLES),
        );
        assert_eq!(h.len(), MAX_LAG_COMP_SAMPLES);
        assert_eq!(h.samples[0].0, step);
        assert!(h.at(0.0).is_none(), "oldest evicted by the cap");
        assert_eq!(h.at(step).unwrap(), &mk_box(1));
        assert_eq!(
            h.at(MAX_LAG_COMP_SAMPLES as f32 * step).unwrap(),
            &mk_box(MAX_LAG_COMP_SAMPLES)
        );
    }

    #[test]
    fn ray_aabb_slab_cases() {
        let c = Vec3::new(0.0, 0.0, 5.0);
        let half = Vec3::new(1.0, 1.0, 1.0);
        // Straight hit: front face at z=4.
        let d = ray_hits_aabb(Vec3::ZERO, Vec3::Z, c, half).unwrap();
        assert!((d - 4.0).abs() < 1e-6);
        // Parallel outside a slab: miss.
        assert!(ray_hits_aabb(Vec3::new(5.0, 0.0, 0.0), Vec3::Z, c, half).is_none());
        // Box behind the ray: miss.
        assert!(ray_hits_aabb(Vec3::new(0.0, 0.0, 10.0), Vec3::Z, c, half).is_none());
        // Origin inside: distance 0.
        assert_eq!(ray_hits_aabb(c, Vec3::Z, c, half), Some(0.0));
        // Diagonal ray passing beside the box: miss; through it: hit.
        let diag = Vec3::new(1.0, 0.0, 1.0).normalize();
        assert!(ray_hits_aabb(Vec3::new(-5.0, 3.0, 0.0), diag, c, half).is_none());
        assert!(ray_hits_aabb(Vec3::new(-5.0, 0.0, 0.0), diag, c, half).is_some());
        // Degenerate / invalid inputs.
        assert!(ray_hits_aabb(Vec3::ZERO, Vec3::ZERO, c, half).is_none());
        assert!(ray_hits_aabb(Vec3::ZERO, Vec3::Z, c, Vec3::new(-1.0, 1.0, 1.0)).is_none());
        assert!(ray_hits_aabb(Vec3::ZERO, Vec3::Z, c, Vec3::new(f32::NAN, 1.0, 1.0)).is_none());
    }

    #[test]
    fn player_hitboxes_head_priority() {
        let feet = Vec3::new(0.0, 1.0, 10.0);
        let (bc, bh) = player_body_box(feet);
        assert_eq!(bc, Vec3::new(0.0, 1.9, 10.0));
        assert_eq!(bh, Vec3::new(0.35, 0.9, 0.35));
        let (hc, hh) = player_head_box(feet);
        assert_eq!(hc, Vec3::new(0.0, 2.62, 10.0));
        assert_eq!(hh, Vec3::new(0.18, 0.18, 0.18));

        // Horizontal shot at head height from the front: head wins even
        // though the containing body box is entered first.
        let origin = Vec3::new(0.0, 1.0 + 1.62, 0.0);
        let hit = ray_hits_player(origin, Vec3::Z, feet).unwrap();
        assert!(hit.head);
        assert!(
            hit.distance > 9.0 && hit.distance < 10.0,
            "{}",
            hit.distance
        );
        // Shot at knee height: body only.
        let knee = ray_hits_player(Vec3::new(0.0, 1.2, 0.0), Vec3::Z, feet).unwrap();
        assert!(!knee.head);
        assert!((knee.distance - 9.65).abs() < 1e-5, "{}", knee.distance);
        // Shot wide of the player: miss.
        assert!(ray_hits_player(Vec3::new(2.0, 1.2, 0.0), Vec3::Z, feet).is_none());
    }

    // --------------------------------------------------------------- interest

    #[test]
    fn interest_intervals_and_range() {
        assert_eq!(snapshot_interval_for_distance(0.0), 3);
        assert_eq!(snapshot_interval_for_distance(50.0), 3);
        assert_eq!(snapshot_interval_for_distance(50.1), 6);
        assert_eq!(snapshot_interval_for_distance(120.0), 6);
        assert_eq!(snapshot_interval_for_distance(120.1), 12);
        assert_eq!(snapshot_interval_for_distance(250.0), 12);
        assert_eq!(snapshot_interval_for_distance(250.1), SNAPSHOT_INTERVAL_OFF);
        assert_eq!(
            snapshot_interval_for_distance(f32::NAN),
            SNAPSHOT_INTERVAL_OFF
        );
        assert_eq!(snapshot_interval_for_distance(-5.0), 3);

        assert!(in_interest_range(0.0));
        assert!(in_interest_range(250.0));
        assert!(!in_interest_range(250.1));
        assert!(!in_interest_range(f32::INFINITY));
        assert!(!in_interest_range(f32::NAN));
    }
}
