//! Authoritative server binary (skeleton — netcode subagent owns this file
//! tree under crates/server/src/).
//! Headless Bevy app (MinimalPlugins), UDP socket, fixed 60 Hz sim.

use bevy::prelude::*;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

#[derive(Resource)]
struct ServerState {
    tick: u64,
    started: Instant,
    packets_seen: u64,
    socket: Option<UdpSocket>,
}

fn sim_tick(mut state: ResMut<ServerState>) {
    state.tick += 1;
    // Drain socket non-blocking (skeleton transport; full input queues etc.
    // are implemented by the server subagent in this crate).
    let mut got = 0u64;
    if let Some(sock) = &state.socket {
        let mut buf = [0u8; 2048];
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, _addr)) => {
                    got += 1;
                    let _ = n;
                }
                Err(_) => break,
            }
        }
    }
    state.packets_seen += got;
    if state.tick % 60 == 0 {
        info!(
            "tick {} elapsed={:.1}s packets={}",
            state.tick,
            state.started.elapsed().as_secs_f32(),
            state.packets_seen
        );
    }
}

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(7777);
    let socket = UdpSocket::bind(("0.0.0.0", port)).expect("bind server socket");
    socket.set_nonblocking(true).ok();
    socket.set_read_timeout(Some(Duration::from_millis(1))).ok();
    eprintln!(
        "battle-royale server: UDP 0.0.0.0:{port} (protocol v{})",
        shared::PROTOCOL_VERSION
    );

    App::new()
        .add_plugins(MinimalPlugins)
        .insert_resource(ServerState {
            tick: 0,
            packets_seen: 0,
            socket: Some(socket),
            started: Instant::now(),
        })
        .add_systems(FixedUpdate, sim_tick)
        .run();
}
