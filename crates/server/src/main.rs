//! Authoritative server binary: headless Bevy app (MinimalPlugins),
//! FixedUpdate 60 Hz, thin custom UDP transport (std sockets + postcard).
//!
//! Modes:
//! - `cargo run -p server -- [port]` — UDP server (default port 7777).
//! - `cargo run -p server -- --bots N --seconds S` — headless bot harness,
//!   no sockets; see `sim::run_bots`.
//!
//! Fake lag for UDP mode via env: `SERVER_FAKE_LAG_MS`, `SERVER_FAKE_JITTER_MS`,
//! `SERVER_FAKE_LOSS_PCT` (both directions). Bots mode honours the same vars
//! (lag defaults to 75 ms each way there) plus `BOT_SEED`.
//!
//! Persistence: UDP mode uses the lobby sim backed by a file SQLite store
//! (`BR_DB` env, default `battle.db`); bots mode uses an in-memory store.

mod sim;

use bevy::prelude::*;
use sim::{Lcg, Outgoing, ServerSim, encode_server_chunked};
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::time::Instant;
use tools::LagQueue;

#[derive(Resource)]
struct ServerApp {
    sim: ServerSim,
    socket: UdpSocket,
    started: Instant,
    addr_to_id: HashMap<SocketAddr, u16>,
    id_to_addr: HashMap<u16, SocketAddr>,
    /// Fake-lag queues wrapping the transport (both directions).
    incoming: LagQueue<(SocketAddr, Vec<u8>)>,
    outgoing: LagQueue<(SocketAddr, Vec<u8>)>,
    rng: Lcg,
    lag_ms: u32,
    jitter_ms: u32,
    loss_pct: u32,
    packets_seen: u64,
    packets_dropped_garbage: u64,
    packets_dropped_lag: u64,
}

fn ms_to_ticks(ms: u32) -> u32 {
    ((ms as f32 / 1000.0) * 60.0).round() as u32
}

/// Enqueue with fake lag (per-packet jitter + loss), tools LagQueue semantics.
#[allow(clippy::too_many_arguments)]
fn enqueue_lagged(
    q: &mut LagQueue<(SocketAddr, Vec<u8>)>,
    tick: u64,
    item: (SocketAddr, Vec<u8>),
    lag_ms: u32,
    jitter_ms: u32,
    loss_pct: u32,
    rng: &mut Lcg,
    dropped: &mut u64,
) {
    if loss_pct > 0 && rng.next_range(100) < loss_pct as u64 {
        *dropped += 1;
        return;
    }
    let jitter_ticks = ms_to_ticks(jitter_ms);
    q.delay_ticks = ms_to_ticks(lag_ms)
        + if jitter_ticks > 0 {
            rng.next_range(jitter_ticks as u64 + 1) as u32
        } else {
            0
        };
    q.push(tick, item);
}

impl ServerApp {
    fn enqueue_incoming(&mut self, tick: u64, item: (SocketAddr, Vec<u8>)) {
        enqueue_lagged(
            &mut self.incoming,
            tick,
            item,
            self.lag_ms,
            self.jitter_ms,
            self.loss_pct,
            &mut self.rng,
            &mut self.packets_dropped_lag,
        );
    }

    fn enqueue_outgoing_item(&mut self, tick: u64, item: (SocketAddr, Vec<u8>)) {
        enqueue_lagged(
            &mut self.outgoing,
            tick,
            item,
            self.lag_ms,
            self.jitter_ms,
            self.loss_pct,
            &mut self.rng,
            &mut self.packets_dropped_lag,
        );
    }

    /// Route sim outgoings to client addrs -> encode (chunked <=1200 B)
    /// -> outgoing fake-lag queue.
    fn queue_outgoings(&mut self, outs: Vec<Outgoing>, tick: u64) {
        for o in outs {
            let Some(&addr) = self.id_to_addr.get(&o.to) else {
                continue;
            };
            for chunk in encode_server_chunked(&o.msg) {
                debug_assert!(chunk.len() <= shared::MAX_PACKET_BYTES);
                self.enqueue_outgoing_item(tick, (addr, chunk));
            }
        }
    }

    /// One decoded-wire packet from a client addr.
    fn process_packet(&mut self, addr: SocketAddr, bytes: &[u8]) {
        let tick = self.sim.tick_count;
        let Ok(msg) = shared::decode_client(bytes) else {
            self.packets_dropped_garbage += 1;
            return; // garbage: drop silently (counted)
        };
        let outs: Vec<Outgoing> = match &msg {
            shared::ClientMsg::Hello { version, name } => {
                if *version != shared::PROTOCOL_VERSION {
                    eprintln!(
                        "[server] kick {addr}: protocol {version} != {}",
                        shared::PROTOCOL_VERSION
                    );
                    return; // kick: no reply
                }
                let id = match self.addr_to_id.get(&addr) {
                    Some(&id) => id,
                    None => match self.sim.add_player(name.clone(), Some(addr)) {
                        Some(id) => {
                            self.addr_to_id.insert(addr, id);
                            self.id_to_addr.insert(id, addr);
                            eprintln!("[server] player {id} ({name}) joined from {addr}");
                            id
                        }
                        None => return, // match full
                    },
                };
                self.sim.handle_client_msg(id, &msg)
            }
            _ => {
                let Some(&id) = self.addr_to_id.get(&addr) else {
                    eprintln!("[server] dropping non-Hello packet from unknown {addr}");
                    return;
                };
                self.sim.handle_client_msg(id, &msg)
            }
        };
        self.queue_outgoings(outs, tick);
    }
}

fn fixed_tick(mut app: ResMut<ServerApp>) {
    let tick = app.sim.tick_count + 1;

    // 1) Drain the UDP socket (non-blocking) into the incoming lag queue.
    {
        let mut received: Vec<(SocketAddr, Vec<u8>)> = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok((n, addr)) = app.socket.recv_from(&mut buf) {
            received.push((addr, buf[..n].to_vec()));
        } // Err(WouldBlock) = drained
        app.packets_seen += received.len() as u64;
        for item in received {
            app.enqueue_incoming(tick, item);
        }
    }

    // 2) Deliver due incoming packets to the sim.
    loop {
        let item = app.incoming.poll(tick);
        match item {
            Some((addr, bytes)) => app.process_packet(addr, &bytes),
            None => break,
        }
    }

    // 3) Advance the authoritative sim one tick; route its outputs.
    let outs = app.sim.tick();
    app.queue_outgoings(outs, tick);

    // 4) Flush due outgoing packets to clients.
    loop {
        let item = app.outgoing.poll(tick);
        match item {
            Some((addr, bytes)) => {
                let _ = app.socket.send_to(&bytes, addr);
            }
            None => break,
        }
    }

    if tick.is_multiple_of(300) {
        info!(
            "tick {} elapsed={:.1}s players={} packets={} garbage={} lag_dropped={}",
            tick,
            app.started.elapsed().as_secs_f32(),
            app.sim.players.len(),
            app.packets_seen,
            app.packets_dropped_garbage,
            app.packets_dropped_lag
        );
    }
}

// ---------------------------------------------------------------------------
// Args / env
// ---------------------------------------------------------------------------

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

struct Args {
    bots: Option<usize>,
    seconds: u64,
    port: u16,
}

fn parse_args() -> Args {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut bots: Option<usize> = None;
    let mut seconds: u64 = 5;
    let mut port: u16 = 7777;
    let mut i = 0;
    while i < raw.len() {
        let a = &raw[i];
        let (key, inline_val): (&str, Option<&str>) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (a.as_str(), None),
        };
        let take_val = |inline: Option<&str>, i: &mut usize| -> Option<String> {
            if let Some(v) = inline {
                Some(v.to_string())
            } else if *i + 1 < raw.len() {
                *i += 1;
                Some(raw[*i].clone())
            } else {
                None
            }
        };
        match key {
            "--bots" => {
                bots = take_val(inline_val, &mut i)
                    .and_then(|v| v.parse::<usize>().ok())
                    .or(Some(0));
            }
            "--seconds" => {
                if let Some(v) = take_val(inline_val, &mut i) {
                    seconds = v.parse().unwrap_or(5);
                }
            }
            "--port" => {
                if let Some(v) = take_val(inline_val, &mut i) {
                    port = v.parse().unwrap_or(7777);
                }
            }
            _ => {
                if let Ok(p) = a.parse::<u16>() {
                    port = p; // legacy positional port (skeleton behaviour)
                } else {
                    eprintln!("[server] ignoring unknown arg {a:?}");
                }
            }
        }
        i += 1;
    }
    Args {
        bots,
        seconds,
        port,
    }
}

fn main() {
    let args = parse_args();

    // --- headless bot harness: no sockets, no Bevy app ---
    if let Some(n_bots) = args.bots {
        if n_bots == 0 || n_bots > 20 {
            eprintln!("[bots] --bots must be 1..=20, got {n_bots}");
            std::process::exit(2);
        }
        if args.seconds == 0 {
            eprintln!("[bots] --seconds must be >= 1");
            std::process::exit(2);
        }
        let seed: u64 = std::env::var("BOT_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0xC0FFEE);
        let lag_up = env_u32("SERVER_FAKE_LAG_MS").unwrap_or(75);
        let lag_down = lag_up;
        let jitter_ms = env_u32("SERVER_FAKE_JITTER_MS").unwrap_or(0);
        let loss_pct = env_u32("SERVER_FAKE_LOSS_PCT").unwrap_or(0).min(100);
        eprintln!("[bots] using in-memory store (no file DB)");
        let _stats = sim::run_bots(
            n_bots,
            args.seconds,
            seed,
            lag_up,
            lag_down,
            jitter_ms,
            loss_pct,
        );
        return;
    }

    // --- UDP server ---
    let lag_ms = env_u32("SERVER_FAKE_LAG_MS").unwrap_or(0);
    let jitter_ms = env_u32("SERVER_FAKE_JITTER_MS").unwrap_or(0);
    let loss_pct = env_u32("SERVER_FAKE_LOSS_PCT").unwrap_or(0).min(100);
    let socket = UdpSocket::bind(("0.0.0.0", args.port)).expect("bind server socket");
    socket.set_nonblocking(true).ok();
    eprintln!(
        "battle-royale server: UDP 0.0.0.0:{} (protocol v{}, fake_lag={}ms jitter={}ms loss={}%) db={}",
        args.port,
        shared::PROTOCOL_VERSION,
        lag_ms,
        jitter_ms,
        loss_pct,
        sim::default_db_path()
    );

    // Live bots fill the match in UDP mode (BR_BOTS, default 5, 0=off,
    // max 19 so a human seat always remains). They join ready-flagged.
    let mut sim = ServerSim::new_with_lobby();
    let n_live_bots = env_u32("BR_BOTS").unwrap_or(5).min(19) as usize;
    if n_live_bots > 0 {
        let bot_seed: u64 = std::env::var("BOT_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0xC0FFEE);
        for i in 0..n_live_bots {
            sim.add_bot(format!("bot-{i}"), bot_seed);
        }
        eprintln!("[bots] {n_live_bots} live bot(s) joined the lobby");
    }

    App::new()
        .add_plugins(MinimalPlugins)
        .insert_resource(ServerApp {
            // Lobby sim + file SQLite store (BR_DB, default battle.db).
            sim,
            socket,
            started: Instant::now(),
            addr_to_id: HashMap::new(),
            id_to_addr: HashMap::new(),
            incoming: LagQueue::new(0),
            outgoing: LagQueue::new(0),
            rng: Lcg::new(0x5EED_1234),
            lag_ms,
            jitter_ms,
            loss_pct,
            packets_seen: 0,
            packets_dropped_garbage: 0,
            packets_dropped_lag: 0,
        })
        .add_systems(FixedUpdate, fixed_tick)
        .run();
}
