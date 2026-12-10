//! Wire messages (plan NETCODE). Versioned, postcard-encoded, every packet
//! < 1200 bytes. Quantized snapshots. Pure data — no sockets live here.

use crate::movement::{GrapplePhase, MoveState, PlayerInput};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_PACKET_BYTES: usize = 1200;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        version: u16,
        name: String,
    },
    /// Batched every 2 ticks (30 Hz). Carries last 3 unacked inputs.
    InputBatch {
        inputs: Vec<PlayerInput>,
    },
    Fire {
        seq: u32,
        server_time_estimate: f32,
        origin: glam::Vec3,
        dir: glam::Vec3,
        weapon_id: String,
    },
    Ping {
        t: f32,
    },
    /// Reliable discrete event (low frequency).
    Reliable(ReliableClientEvent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ReliableClientEvent {
    RequestResync,
    ShopPurchase { skin_id: String },
    Ready,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotPlayer {
    pub id: u16,
    /// Position quantized to 0.01 m (cm).
    pub pos_cm: [i32; 3],
    /// Velocity quantized to 0.05 m/s.
    pub vel_q: [i16; 3],
    /// Yaw quantized to 1/256 turn.
    pub yaw_q: u16,
    pub health: u8,
    pub shield: u8,
    pub move_state: u8,
    pub grappling: bool,
}

impl SnapshotPlayer {
    pub fn move_state(&self) -> MoveState {
        match self.move_state {
            1 => MoveState::Sprint,
            2 => MoveState::Airborne,
            3 => MoveState::Sliding,
            4 => MoveState::Mantling,
            5 => MoveState::Dead,
            _ => MoveState::Walk,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AckState {
    pub last_seq: u32,
    pub pos_cm: [i32; 3],
    pub vel_q: [i16; 3],
    pub yaw_q: u16,
    pub move_state: u8,
    pub grapple_phase: u8,
    pub health: u8,
    pub shield: u8,
    pub alive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        player_id: u16,
        protocol: u16,
        tick_rate: u32,
    },
    Ack(AckState),
    Snapshot {
        server_time: f32,
        players: Vec<SnapshotPlayer>,
    },
    Pong {
        t: f32,
        server_time: f32,
    },
    Reliable(ReliableServerEvent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ReliableServerEvent {
    GrappleConfirm {
        anchor: glam::Vec3,
    },
    GrappleReject,
    Death {
        cause: String,
    },
    Resync {
        pos_cm: [i32; 3],
    },
    HitConfirm {
        seq: u32,
        damage: f32,
        killed: bool,
    },
    HitRetract {
        seq: u32,
    },
    MatchEnd {
        winner_id: u16,
    },
    ZoneWarning {
        new_radius: f32,
    },
    ShopResult {
        skin_id: String,
        ok: bool,
        reason: String,
    },
}

pub fn quantize_cm(v: f32) -> i32 {
    (v * 100.0).round() as i32
}
pub fn dequantize_cm(q: i32) -> f32 {
    q as f32 / 100.0
}
pub fn quantize_vel(v: f32) -> i16 {
    (v * 20.0).round().clamp(-32768.0, 32767.0) as i16
}
pub fn dequantize_vel(q: i16) -> f32 {
    q as f32 / 20.0
}
pub fn quantize_yaw(yaw: f32) -> u16 {
    let t = (yaw / std::f32::consts::TAU).fract();
    let t = if t < 0.0 { t + 1.0 } else { t };
    (t * 65536.0) as u16
}
pub fn grapple_phase_id(p: GrapplePhase) -> u8 {
    match p {
        GrapplePhase::Ready => 0,
        GrapplePhase::Attached => 1,
        GrapplePhase::Cooldown => 2,
    }
}

fn encode<T: Serialize>(tag: u8, msg: &T) -> Vec<u8> {
    let mut body = postcard::to_allocvec(msg).expect("postcard encode infallible for our types");
    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(tag);
    out.append(&mut body);
    out
}
fn decode<'a, T: serde::Deserialize<'a>>(tag: u8, bytes: &'a [u8]) -> Result<T, postcard::Error> {
    if bytes.is_empty() || bytes[0] != tag {
        return Err(postcard::Error::DeserializeUnexpectedEnd);
    }
    postcard::from_bytes(&bytes[1..])
}

pub fn encode_client(m: &ClientMsg) -> Vec<u8> {
    encode(1, m)
}
pub fn encode_server(m: &ServerMsg) -> Vec<u8> {
    encode(2, m)
}
pub fn decode_client(b: &[u8]) -> Result<ClientMsg, postcard::Error> {
    decode(1, b)
}
pub fn decode_server(b: &[u8]) -> Result<ServerMsg, postcard::Error> {
    decode(2, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packet_size_budget() {
        let snap = ServerMsg::Snapshot {
            server_time: 1.0,
            players: (0..20)
                .map(|i| SnapshotPlayer {
                    id: i,
                    pos_cm: [100, 200, 300],
                    vel_q: [1, 2, 3],
                    yaw_q: 42,
                    health: 100,
                    shield: 50,
                    move_state: 0,
                    grappling: false,
                })
                .collect(),
        };
        let bytes = encode_server(&snap);
        assert!(
            bytes.len() <= MAX_PACKET_BYTES,
            "snapshot {} bytes",
            bytes.len()
        );
        assert_eq!(decode_server(&bytes).unwrap(), snap);
    }
    #[test]
    fn quantization_round_trip() {
        assert!((dequantize_cm(quantize_cm(12.345)) - 12.35).abs() < 1e-4);
    }
}
