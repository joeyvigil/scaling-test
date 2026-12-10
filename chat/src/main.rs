//! Chat server for the scaling experiment (stage 6): how many open connections and how many
//! messages can one small server carry?
//!
//! GET /ws?user=1&rooms=3,4        WebSocket. Send {"room":3,"body":"hi"}; everyone connected
//!                                 to the room, the sender included, receives
//!                                 {"id":..,"room":3,"user":1,"body":"hi"}.
//! GET /rooms/{id}/messages        newest 50 messages; ?before=ID pages back
//! GET /stats, GET /health
//!
//! A message is committed to Postgres before anyone receives it, so nobody sees a message
//! that a crash could lose, and the sender's own copy is the confirmation. Commits are
//! batched as in stage 1: everything that arrived during the previous commit goes into the
//! next. One task stores and delivers all messages, so a room sees them in id order.
//!
//! One process only: rooms live in memory, so a second server would need a way to pass
//! messages between servers. `user` and `rooms` are taken on trust; there is no login.
//!
//! Env: DATABASE_URL, PORTS (default 8080; comma separated. One client address can open at
//! most ~64,000 connections to one port, so a single load generator needs several),
//! WS_BUFFER (bytes of read buffer per connection, default 4096), POOL_SIZE (default 8).

use axum::{
    Json, Router,
    extract::{
        Path, Query, State, WebSocketUpgrade,
        ws::{Message, Utf8Bytes, WebSocket},
    },
    http::StatusCode,
    response::Response,
    routing::get,
};
use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const MAX_BODY: usize = 4000;
/// Messages a connection may have waiting before it counts as too slow and is closed.
const OUTBOX: usize = 256;
const PING_EVERY: Duration = Duration::from_secs(30);

struct Incoming {
    room: i32,
    user: i32,
    body: String,
}

struct Member {
    conn: u64,
    outbox: mpsc::Sender<Utf8Bytes>,
}

#[derive(Default)]
struct Counters {
    connections: AtomicU64,
    next_conn: AtomicU64,
    messages: AtomicU64,
    batches: AtomicU64,
    deliveries: AtomicU64,
    closed_slow: AtomicU64,
    failed: AtomicU64,
}

struct Chat {
    rooms: Mutex<HashMap<i32, Vec<Member>>>,
    store: mpsc::Sender<Incoming>,
    pool: deadpool_postgres::Pool,
    count: Counters,
    ws_buffer: usize,
}

type ApiError = (StatusCode, &'static str);

fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    eprintln!("error: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

// ---------- connections ----------

#[derive(Deserialize)]
struct Join {
    user: i32,
    rooms: String,
}

async fn ws(State(chat): State<Arc<Chat>>, Query(join): Query<Join>, up: WebSocketUpgrade) -> Result<Response, ApiError> {
    let rooms: Vec<i32> = join
        .rooms
        .split(',')
        .map(|r| r.parse())
        .collect::<Result<_, _>>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "rooms must be a comma-separated list of numbers"))?;
    // The library's default read buffer is 128 KiB per connection, sized for few, busy ones.
    let up = up.read_buffer_size(chat.ws_buffer).write_buffer_size(0).max_message_size(4 * MAX_BODY);
    Ok(up.on_upgrade(move |socket| connection(chat, socket, join.user, rooms)))
}

async fn connection(chat: Arc<Chat>, mut socket: WebSocket, user: i32, rooms: Vec<i32>) {
    let conn = chat.count.next_conn.fetch_add(1, Relaxed);
    let (outbox, mut inbox) = mpsc::channel::<Utf8Bytes>(OUTBOX);
    {
        let mut all = chat.rooms.lock().unwrap();
        for r in &rooms {
            all.entry(*r).or_default().push(Member { conn, outbox: outbox.clone() });
        }
    }
    drop(outbox); // only the rooms hold it now, so removal from them ends `inbox`
    chat.count.connections.fetch_add(1, Relaxed);

    // Spread the pings of connections opened together.
    let first = PING_EVERY / 2 + PING_EVERY.mul_f64((conn.wrapping_mul(0x9E37_79B9) % 1000) as f64 / 2000.0);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + first, PING_EVERY);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            out = inbox.recv() => {
                let Some(text) = out else { break }; // closed for being too slow
                if socket.feed(Message::Text(text)).await.is_err() { break }
                // Whatever else is waiting goes out in the same write.
                let mut ok = true;
                while let Ok(text) = inbox.try_recv() {
                    if socket.feed(Message::Text(text)).await.is_err() { ok = false; break }
                }
                if !ok || socket.flush().await.is_err() { break }
            }
            msg = socket.recv() => {
                heard = Instant::now();
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        #[derive(Deserialize)]
                        struct Send { room: i32, body: String }
                        let Ok(m) = serde_json::from_str::<Send>(&text) else { break };
                        if !rooms.contains(&m.room) || m.body.len() > MAX_BODY { break }
                        // Waits when storing can't keep up, which slows the sender down.
                        if chat.store.send(Incoming { room: m.room, user, body: m.body }).await.is_err() { break }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            _ = ping.tick() => {
                if heard.elapsed() > PING_EVERY * 3 || socket.send(Message::Ping(Default::default())).await.is_err() { break }
            }
        }
    }
    leave(&chat, conn, &rooms);
    chat.count.connections.fetch_sub(1, Relaxed);
}

fn leave(chat: &Chat, conn: u64, rooms: &[i32]) {
    let mut all = chat.rooms.lock().unwrap();
    for r in rooms {
        if let Some(members) = all.get_mut(r) {
            members.retain(|m| m.conn != conn);
            if members.is_empty() {
                all.remove(r);
            }
        }
    }
}

// ---------- storing and delivering ----------

async fn store_and_deliver(chat: Arc<Chat>, mut rx: mpsc::Receiver<Incoming>) {
    let mut buf = Vec::with_capacity(512);
    while rx.recv_many(&mut buf, 512).await > 0 {
        let batch = std::mem::take(&mut buf);
        match store(&chat.pool, &batch).await {
            Ok(ids) => deliver(&chat, ids, batch),
            // Nobody has seen these messages, and their senders never get them confirmed.
            Err(e) => {
                eprintln!("storing {} messages failed: {e}", batch.len());
                chat.count.failed.fetch_add(batch.len() as u64, Relaxed);
            }
        }
        chat.count.batches.fetch_add(1, Relaxed);
    }
}

async fn store(pool: &deadpool_postgres::Pool, batch: &[Incoming]) -> Result<Vec<i64>, Box<dyn std::error::Error + Send + Sync>> {
    let client = pool.get().await?;
    let next = client.prepare_cached("SELECT nextval('messages_id_seq') FROM generate_series(1, $1::int)").await?;
    let mut ids: Vec<i64> = client.query(&next, &[&(batch.len() as i32)]).await?.iter().map(|r| r.get(0)).collect();
    ids.sort_unstable();
    let rooms: Vec<i32> = batch.iter().map(|m| m.room).collect();
    let users: Vec<i32> = batch.iter().map(|m| m.user).collect();
    let bodies: Vec<&str> = batch.iter().map(|m| m.body.as_str()).collect();
    let insert = client
        .prepare_cached(
            "INSERT INTO messages (id, room_id, user_id, body)
             SELECT * FROM unnest($1::bigint[], $2::int[], $3::int[], $4::text[])",
        )
        .await?;
    client.execute(&insert, &[&ids, &rooms, &users, &bodies]).await?;
    Ok(ids)
}

fn deliver(chat: &Chat, ids: Vec<i64>, batch: Vec<Incoming>) {
    #[derive(Serialize)]
    struct Out<'a> {
        id: i64,
        room: i32,
        user: i32,
        body: &'a str,
    }
    let mut rooms = chat.rooms.lock().unwrap();
    let mut sent = 0;
    for (id, m) in ids.into_iter().zip(&batch) {
        // Encoded once; every member's copy shares the same bytes.
        let text: Utf8Bytes = serde_json::to_string(&Out { id, room: m.room, user: m.user, body: &m.body }).unwrap().into();
        if let Some(members) = rooms.get_mut(&m.room) {
            members.retain(|member| match member.outbox.try_send(text.clone()) {
                Ok(()) => {
                    sent += 1;
                    true
                }
                Err(_) => {
                    chat.count.closed_slow.fetch_add(1, Relaxed);
                    false
                }
            });
        }
    }
    chat.count.messages.fetch_add(batch.len() as u64, Relaxed);
    chat.count.deliveries.fetch_add(sent, Relaxed);
}

// ---------- HTTP ----------

#[derive(Deserialize)]
struct Page {
    before: Option<i64>,
}

async fn history(State(chat): State<Arc<Chat>>, Path(room): Path<i32>, Query(page): Query<Page>) -> Result<Json<serde_json::Value>, ApiError> {
    let client = chat.pool.get().await.map_err(internal)?;
    let q = client
        .prepare_cached("SELECT id, user_id, body FROM messages WHERE room_id = $1 AND id < $2 ORDER BY id DESC LIMIT 50")
        .await
        .map_err(internal)?;
    let rows = client.query(&q, &[&room, &page.before.unwrap_or(i64::MAX)]).await.map_err(internal)?;
    let list: Vec<_> = rows
        .iter()
        .map(|r| serde_json::json!({ "id": r.get::<_, i64>(0), "user": r.get::<_, i32>(1), "body": r.get::<_, String>(2) }))
        .collect();
    Ok(Json(list.into()))
}

/// Counters, plus the whole machine's CPU time and memory, for the load generator's report.
async fn stats(State(chat): State<Arc<Chat>>) -> Json<serde_json::Value> {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let kb = |text: &str, key: &str| -> u64 {
        text.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|n| n.parse().ok()).unwrap_or(0)
    };
    let (mem, me, cpu) = (read("/proc/meminfo"), read("/proc/self/status"), read("/proc/stat"));
    let t: Vec<u64> = cpu.lines().next().unwrap_or("").split_whitespace().skip(1).take(8).filter_map(|n| n.parse().ok()).collect();
    let c = &chat.count;
    Json(serde_json::json!({
        "connections": c.connections.load(Relaxed), "messages": c.messages.load(Relaxed), "batches": c.batches.load(Relaxed),
        "deliveries": c.deliveries.load(Relaxed), "closed_slow": c.closed_slow.load(Relaxed), "failed": c.failed.load(Relaxed),
        "process_mb": kb(&me, "VmRSS:") / 1024,
        "machine_used_mb": (kb(&mem, "MemTotal:") - kb(&mem, "MemAvailable:")) / 1024, "machine_mb": kb(&mem, "MemTotal:") / 1024,
        "cpu_total": t.iter().sum::<u64>(), "cpu_idle": t.get(3).unwrap_or(&0) + t.get(4).unwrap_or(&0),
    }))
}

#[tokio::main]
async fn main() {
    let var = |k: &str, d: &str| env::var(k).unwrap_or_else(|_| d.into());
    let url = env::var("DATABASE_URL").expect("DATABASE_URL");
    let mgr = deadpool_postgres::Manager::from_config(
        url.parse().expect("bad DATABASE_URL"),
        tokio_postgres::NoTls,
        deadpool_postgres::ManagerConfig { recycling_method: deadpool_postgres::RecyclingMethod::Fast },
    );
    let pool = deadpool_postgres::Pool::builder(mgr).max_size(var("POOL_SIZE", "8").parse().expect("POOL_SIZE")).build().expect("pool");
    let client = loop {
        match pool.get().await {
            Ok(c) => break c,
            Err(e) => {
                eprintln!("waiting for postgres: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS messages (
                 id      bigserial   PRIMARY KEY,
                 room_id integer     NOT NULL,
                 user_id integer     NOT NULL,
                 body    text        NOT NULL,
                 sent_at timestamptz NOT NULL DEFAULT now());
             CREATE INDEX IF NOT EXISTS messages_room ON messages (room_id, id);",
        )
        .await
        .expect("schema");
    drop(client);

    let (store, rx) = mpsc::channel(65_536);
    let ws_buffer = var("WS_BUFFER", "4096").parse().expect("WS_BUFFER");
    let chat = Arc::new(Chat { rooms: Mutex::default(), store, pool, count: Counters::default(), ws_buffer });
    tokio::spawn(store_and_deliver(chat.clone(), rx));
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/stats", get(stats))
        .route("/ws", get(ws))
        .route("/rooms/{id}/messages", get(history))
        .with_state(chat);

    let mut servers = tokio::task::JoinSet::new();
    for port in var("PORTS", "8080").split(',') {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        socket.bind(format!("0.0.0.0:{port}").parse().expect("PORTS")).unwrap();
        let listener = socket.listen(4096).unwrap(); // see app/src/main.rs: the default, 128, drops bursts
        use axum::serve::ListenerExt;
        let listener = listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
        eprintln!("chat listening on :{port} (read buffer {ws_buffer} bytes per connection)");
        servers.spawn(axum::serve(listener, app.clone()).into_future());
    }
    servers.join_next().await;
}
