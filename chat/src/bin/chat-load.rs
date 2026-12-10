//! Load generator for the chat server: opens many connections, sends messages at a fixed
//! rate (open model: a message's clock starts when it was due, whether or not it got out on
//! time), and accounts for every delivery.
//!
//! chat-load --urls http://HOST:8080[,http://HOST:8081] [--room-size 6] [--body 100]
//!     [--connect-rate 2000]                new connections per second
//!     [--conns 10000,25000,50000]          connection counts to stop at
//!     [--base-rate 700] [--base-secs 20]   messages/s and time at each connection count
//!     [--rates 1000,2000,4000]             then messages/s to try with all of them open
//!     [--secs 30] [--slo-ms 50]
//!
//! User i is in room i / room-size, so every message should reach room-size connections. A
//! step passes with p99 delivery time within the limit, nothing missing, no connection lost,
//! and at least 95% of the rate sent.

use futures_util::{SinkExt, StreamExt};
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Semaphore, mpsc},
    time::sleep,
};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

static T0: LazyLock<Instant> = LazyLock::new(Instant::now);
static STEP: AtomicU64 = AtomicU64::new(0);
static OPEN: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);
static CONNECT_RETRIES: AtomicU64 = AtomicU64::new(0);
/// Deliveries of the current step by delivery time, in 0.1 ms buckets up to 10 s.
static TIMES: LazyLock<Vec<AtomicU64>> = LazyLock::new(|| (0..100_000).map(|_| AtomicU64::new(0)).collect());

fn now_us() -> u64 {
    T0.elapsed().as_micros() as u64
}

/// The number after `key` in a message body like "s=3;t=12345|xxxx".
fn field(text: &str, key: &str) -> Option<u64> {
    let rest = &text[text.find(key)? + key.len()..];
    rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse().ok()
}

async fn connect(url: &str, user: usize, room: usize) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, String> {
    let host = url.trim_start_matches("http://");
    let tcp = TcpStream::connect(host).await.map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let cfg = WebSocketConfig::default().read_buffer_size(4096).write_buffer_size(0);
    let (ws, _) = tokio_tungstenite::client_async_with_config(format!("ws://{host}/ws?user={user}&rooms={room}"), tcp, Some(cfg))
        .await
        .map_err(|e| e.to_string())?;
    Ok(ws)
}

/// One user: sends when told to (with the time each message was due), times what arrives.
async fn user(mut ws: tokio_tungstenite::WebSocketStream<TcpStream>, mut due: mpsc::UnboundedReceiver<u64>, room: usize, pad: Arc<str>) {
    OPEN.fetch_add(1, Relaxed);
    loop {
        tokio::select! {
            t = due.recv() => {
                let Some(t) = t else { break };
                let text = format!("{{\"room\":{room},\"body\":\"s={};t={t}|{pad}\"}}", STEP.load(Relaxed));
                if ws.send(Message::Text(text.into())).await.is_err() { break }
            }
            m = ws.next() => match m {
                Some(Ok(Message::Text(text))) => {
                    if field(&text, "s=") == Some(STEP.load(Relaxed)) && let Some(t) = field(&text, ";t=") {
                        let bucket = (now_us().saturating_sub(t) / 100).min(TIMES.len() as u64 - 1);
                        TIMES[bucket as usize].fetch_add(1, Relaxed);
                    }
                }
                // tungstenite queues the pong by itself; flushing sends it.
                Some(Ok(Message::Ping(_))) => if ws.flush().await.is_err() { break },
                Some(Ok(_)) => {}
                _ => break,
            }
        }
    }
    OPEN.fetch_sub(1, Relaxed);
    LOST.fetch_add(1, Relaxed);
}

async fn server_stats(url: &str) -> serde_json::Value {
    let get = async {
        let host = url.trim_start_matches("http://");
        let mut tcp = TcpStream::connect(host).await.ok()?;
        tcp.write_all(format!("GET /stats HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await.ok()?;
        let mut out = String::new();
        tcp.read_to_string(&mut out).await.ok()?;
        serde_json::from_str(out.split("\r\n\r\n").nth(1)?).ok()
    };
    tokio::time::timeout(Duration::from_secs(10), get).await.ok().flatten().unwrap_or_default()
}

/// Sends `rate` messages/s for `secs` from random users, prints a line, returns pass/fail.
async fn step(users: &[mpsc::UnboundedSender<u64>], url: &str, rate: u64, secs: u64, room_size: u64, slo_ms: f64) -> bool {
    TIMES.iter().for_each(|b| b.store(0, Relaxed));
    STEP.fetch_add(1, Relaxed);
    let (lost0, before) = (LOST.load(Relaxed), server_stats(url).await);
    let (start, total) = (now_us(), rate * secs);
    let (mut sent, mut rng) = (0u64, 0x2545_F491_4F6C_DD1Du64 ^ start);
    while sent < total {
        // Message 0 is due at once, message n after n / rate seconds.
        let due = ((now_us() - start) * rate / 1_000_000 + 1).min(total);
        while sent < due {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let _ = users[(rng % users.len() as u64) as usize].send(start + sent * 1_000_000 / rate);
            sent += 1;
        }
        sleep(Duration::from_millis(1)).await;
    }
    let after = server_stats(url).await;
    let expected = total * room_size;
    let arrived = || TIMES.iter().map(|b| b.load(Relaxed)).sum::<u64>();
    let in_time = arrived();
    for _ in 0..50 {
        if arrived() >= expected { break }
        sleep(Duration::from_millis(100)).await;
    }
    let counts: Vec<u64> = TIMES.iter().map(|b| b.load(Relaxed)).collect();
    let got: u64 = counts.iter().sum();
    let pct = |q: f64| {
        let (mut seen, want) = (0, (got as f64 * q).ceil() as u64);
        counts.iter().position(|c| { seen += c; seen >= want.max(1) }).unwrap_or(0) as f64 / 10.0
    };
    let d = |k: &str| after[k].as_u64().unwrap_or(0).saturating_sub(before[k].as_u64().unwrap_or(0));
    let busy = 100.0 * (1.0 - d("cpu_idle") as f64 / d("cpu_total").max(1) as f64);
    let (missing, lost) = (expected.saturating_sub(got), LOST.load(Relaxed) - lost0);
    let pass = pct(0.99) <= slo_ms && missing == 0 && lost == 0 && in_time as f64 >= 0.95 * expected as f64;
    println!(
        "{:>7} conns {:>6} msg/s {:>7} deliveries/s  p50 {:>6.1} p95 {:>6.1} p99 {:>7.1} max {:>7.1} ms  missing {missing} lost-conns {lost}  {}  server: cpu {busy:.0}% mem {}/{} MB (process {}) {:.0} msg/batch",
        OPEN.load(Relaxed), rate, in_time / secs, pct(0.5), pct(0.95), pct(0.99), pct(1.0), if pass { "ok  " } else { "FAIL" },
        after["machine_used_mb"], after["machine_mb"], after["process_mb"], d("messages") as f64 / d("batches").max(1) as f64,
    );
    pass
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts: HashMap<&str, &str> = args.chunks(2).map(|c| (c[0].trim_start_matches("--"), c.get(1).map_or("", |v| v))).collect();
    let num = |k: &str, d: u64| opts.get(k).map_or(d, |v| v.parse().unwrap_or_else(|_| panic!("--{k} must be a number")));
    let list = |k: &str| -> Vec<u64> { opts.get(k).map_or(vec![], |v| v.split(',').map(|n| n.parse().expect(k)).collect()) };
    let urls: Vec<String> = opts.get("urls").expect("--urls").split(',').map(|u| u.trim_end_matches('/').to_string()).collect();
    let (room_size, connect_rate, slo) = (num("room-size", 6), num("connect-rate", 2000), num("slo-ms", 50) as f64);
    let pad: Arc<str> = "x".repeat(num("body", 100).saturating_sub(24) as usize).into();
    LazyLock::force(&T0);

    let mut users: Vec<mpsc::UnboundedSender<u64>> = Vec::new();
    let s = server_stats(&urls[0]).await;
    println!("server before: {} MB used of {} MB", s["machine_used_mb"], s["machine_mb"]);
    for target in list("conns") {
        let target = (target / room_size * room_size) as usize; // whole rooms only
        let (begin, first) = (Instant::now(), users.len());
        let limit = Arc::new(Semaphore::new(1000));
        let mut opening = tokio::task::JoinSet::new();
        while users.len() < target {
            let due = (first + (begin.elapsed().as_secs_f64() * connect_rate as f64) as usize).min(target);
            while users.len() < due {
                let i = users.len();
                let (tx, rx) = mpsc::unbounded_channel();
                users.push(tx);
                let (url, limit, pad, room) = (urls[i % urls.len()].clone(), limit.clone(), pad.clone(), i / room_size as usize);
                opening.spawn(async move {
                    let _permit = limit.acquire_owned().await.unwrap();
                    let mut error = String::new();
                    for attempt in 0..5 {
                        match tokio::time::timeout(Duration::from_secs(20), connect(&url, i, room)).await {
                            Ok(Ok(ws)) => { tokio::spawn(user(ws, rx, room, pad)); return Ok(()) }
                            Ok(Err(e)) => error = e,
                            Err(_) => error = "timed out".into(),
                        }
                        CONNECT_RETRIES.fetch_add(1, Relaxed);
                        sleep(Duration::from_millis(500 << attempt)).await;
                    }
                    Err(error)
                });
            }
            sleep(Duration::from_millis(5)).await;
        }
        let (mut failed, mut why) = (0, String::new());
        while let Some(r) = opening.join_next().await {
            if let Err(e) = r.unwrap() { failed += 1; why = e }
        }
        let took = begin.elapsed().as_secs_f64();
        sleep(Duration::from_secs(2)).await;
        let s = server_stats(&urls[0]).await;
        println!(
            "--- {} connections open after {took:.0} s ({:.0}/s), {failed} failed {why}, {} retries; server: {} MB used, process {} MB",
            OPEN.load(Relaxed), (target - first) as f64 / took, CONNECT_RETRIES.swap(0, Relaxed), s["machine_used_mb"], s["process_mb"],
        );
        if failed > 0 || OPEN.load(Relaxed) < target as u64 {
            println!("connection limit reached");
            std::process::exit(1);
        }
        if !step(&users, &urls[0], num("base-rate", 700), num("base-secs", 20), room_size, slo).await && OPEN.load(Relaxed) < target as u64 {
            std::process::exit(1);
        }
    }
    let mut capacity = 0;
    for rate in list("rates") {
        if !step(&users, &urls[0], rate, num("secs", 30), room_size, slo).await { break }
        capacity = rate;
    }
    if opts.contains_key("rates") {
        println!("capacity: {capacity} messages/s, {} deliveries/s (p99 <= {slo} ms)", capacity * room_size);
    }
}
