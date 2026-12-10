//! Catalog service for the scaling experiment.
//!
//! GET  /products/{id}  read one product
//! POST /orders         {"product_id": i32, "quantity": i32}: decrement stock and insert an
//!                      order in one transaction
//! GET  /health
//!
//! DATABASE_URL picks the backend: `postgres://...` or `sqlite:/path/to/file.db`.
//! ORDER_BATCH=1 (Postgres only, stage 1) sends orders through the batcher below; BATCH_MAX
//! (default 512) caps a batch and BATCH_WORKERS (default 1) sets how many commit at once,
//! each owning a share of the products.
//! READ_CACHE=1 (stage 2) caches product responses in memory: up to CACHE_SIZE products
//! (default 100000), each for at most CACHE_TTL_MS (default 10000); see `get_product`.
//! ASYNC_ORDERS=1 (Postgres only, stage 3) answers POST /orders with 202 and a request id
//! once the request is durably queued; a background processor places it later, and
//! GET /orders/{request_id} reports pending, placed or failed. See `pg_accept_batch`.
//! SERVICE (stage 5, Postgres only) runs one part of the app as its own service: `catalog`,
//! `orders` or `gateway`, instead of the default `monolith`. See services.rs.
//! DIAG=1 prints a timing line every second and details of any batch slower than 50 ms
//! (see `mod diag`).
//! SQLITE_SYNC is `NORMAL` (default: commits survive an app crash, not a power loss) or
//! `FULL` (every commit waits for the disk, as Postgres does).

mod services;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, env, sync::Arc};
use tokio::sync::{mpsc, oneshot};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const SELECT_PRODUCT: &str =
    "SELECT id, name, description, price_cents, stock FROM products WHERE id = $1";
const RESERVE_STOCK: &str =
    "UPDATE products SET stock = stock - $2 WHERE id = $1 AND stock >= $2 RETURNING price_cents";
const INSERT_ORDER: &str =
    "INSERT INTO orders (product_id, quantity, total_cents) VALUES ($1, $2, $3) RETURNING id";
// Batcher statements. Rows are locked in id order so concurrent batches can't deadlock.
const BATCH_LOCK: &str =
    "SELECT id, price_cents, stock FROM products WHERE id = ANY($1) ORDER BY id FOR UPDATE";
const BATCH_DECREMENT: &str = "UPDATE products p SET stock = p.stock - d.qty
     FROM unnest($1::int[], $2::bigint[]) AS d(id, qty) WHERE p.id = d.id";
const BATCH_IDS: &str = "SELECT nextval('orders_id_seq') FROM generate_series(1, $1::int)";
const BATCH_INSERT: &str = "INSERT INTO orders (id, product_id, quantity, total_cents)
     SELECT * FROM unnest($1::bigint[], $2::int[], $3::int[], $4::bigint[])";
// Stage 3: the durable order queue.
const REQUEST_IDS: &str = "SELECT nextval('order_requests_id_seq') FROM generate_series(1, $1::int)";
const REQUEST_INSERT: &str = "INSERT INTO order_requests (id, product_id, quantity)
     SELECT * FROM unnest($1::bigint[], $2::int[], $3::int[])";
const REQUEST_CLAIM: &str = "SELECT id, product_id, quantity FROM order_requests
     WHERE status = 0 ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED";
const REQUEST_FINISH: &str = "UPDATE order_requests r
     SET status = u.status, order_id = u.order_id, error = u.error, done_at = clock_timestamp()
     FROM unnest($1::bigint[], $2::smallint[], $3::bigint[], $4::text[]) AS u(id, status, order_id, error)
     WHERE r.id = u.id";
const REQUEST_GET: &str = "SELECT status, order_id, error FROM order_requests WHERE id = $1";
// SQLite numbers `$n` parameters by first appearance, so it gets `?n` versions.
const LITE_SELECT_PRODUCT: &str =
    "SELECT id, name, description, price_cents, stock FROM products WHERE id = ?1";
const LITE_RESERVE_STOCK: &str =
    "UPDATE products SET stock = stock - ?2 WHERE id = ?1 AND stock >= ?2 RETURNING price_cents";
const LITE_INSERT_ORDER: &str =
    "INSERT INTO orders (product_id, quantity, total_cents) VALUES (?1, ?2, ?3) RETURNING id";

#[derive(Serialize)]
struct Product {
    id: i32,
    name: String,
    description: String,
    price_cents: i32,
    stock: i64,
}

#[derive(Serialize, Deserialize)]
struct NewOrder {
    product_id: i32,
    quantity: i32,
}

#[derive(Serialize)]
struct Order {
    id: i64,
    product_id: i32,
    quantity: i32,
    total_cents: i64,
}

type ApiError = (StatusCode, &'static str);
const INTERNAL: ApiError = (StatusCode::INTERNAL_SERVER_ERROR, "internal error");
const NOT_FOUND: ApiError = (StatusCode::NOT_FOUND, "no such product");
const NO_STOCK: ApiError = (StatusCode::CONFLICT, "insufficient stock");

fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    eprintln!("error: {e}");
    INTERNAL
}

enum Db {
    /// pool, the stage 1 order batcher, the stage 3 request acceptor
    Pg(deadpool_postgres::Pool, Option<Batcher<Order>>, Option<Batcher<i64>>),
    Lite(deadpool_sqlite::Pool),
}

struct App {
    db: Db,
    /// Stage 2: product id => the encoded JSON response for GET /products/{id}.
    cache: Option<moka::future::Cache<i32, axum::body::Bytes>>,
}

type AppState = Arc<App>;

// ---------- Postgres ----------

async fn pg_product(pool: &deadpool_postgres::Pool, id: i32) -> Result<Product, ApiError> {
    let client = pool.get().await.map_err(internal)?;
    let stmt = client.prepare_cached(SELECT_PRODUCT).await.map_err(internal)?;
    let row = client.query_opt(&stmt, &[&id]).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    Ok(Product {
        id: row.get(0),
        name: row.get(1),
        description: row.get(2),
        price_cents: row.get(3),
        stock: row.get(4),
    })
}

async fn pg_order(pool: &deadpool_postgres::Pool, o: NewOrder) -> Result<Order, ApiError> {
    let mut client = pool.get().await.map_err(internal)?;
    let tx = client.transaction().await.map_err(internal)?;
    let reserve = tx.prepare_cached(RESERVE_STOCK).await.map_err(internal)?;
    let price: i32 = match tx.query_opt(&reserve, &[&o.product_id, &(o.quantity as i64)]).await {
        Ok(Some(row)) => row.get(0),
        Ok(None) => {
            // Either the product doesn't exist or stock ran out.
            let exists = tx
                .query_opt("SELECT 1 FROM products WHERE id = $1", &[&o.product_id])
                .await
                .map_err(internal)?;
            return Err(if exists.is_some() { NO_STOCK } else { NOT_FOUND });
        }
        Err(e) => return Err(internal(e)),
    };
    let total = price as i64 * o.quantity as i64;
    let insert = tx.prepare_cached(INSERT_ORDER).await.map_err(internal)?;
    let row = tx
        .query_one(&insert, &[&o.product_id, &o.quantity, &total])
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Order { id: row.get(0), product_id: o.product_id, quantity: o.quantity, total_cents: total })
}

// ---------- Postgres order batcher (stage 1) ----------
//
// Each order otherwise costs its own transaction, and so its own wait for the write-ahead
// log to reach the disk: stage 0 showed commits queueing on that flush with the db disk
// ~96% busy. The batcher commits many orders in one transaction, so they share one flush.
//
// Batching is natural: a worker takes whatever queued while its previous batch committed
// (up to BATCH_MAX), so a lone order goes straight through and batches grow only under load.
// A batch costs the same six round trips (BEGIN, lock, ids, update, insert, COMMIT) whatever
// its size, and the stock UPDATE touches each product once, however many orders it has.
//
// With several workers, each owns a share of the products and has its own queue: an order
// goes to the worker that owns its product. Workers then never lock the same rows, so their
// commits and flushes overlap. (Workers sharing one queue were tried: their batches all held
// the popular products and queued on each other's row locks, gaining nothing.)

// The batcher is generic over what a batch produces: placed orders (stage 1) or queued
// request ids (stage 3). `run` turns one batch of orders into one result per order.
type BatchResult<T> = Result<Vec<Result<T, ApiError>>, String>;
type BatchFn<T> = Arc<
    dyn Fn(deadpool_postgres::Pool, Arc<Vec<NewOrder>>) -> std::pin::Pin<Box<dyn std::future::Future<Output = BatchResult<T>> + Send>>
        + Send
        + Sync,
>;
type Queued<T> = (NewOrder, oneshot::Sender<Result<T, ApiError>>, std::time::Instant);

struct Batcher<T> {
    /// One queue per worker; queues[i] carries the orders for the products worker i owns.
    queues: Vec<mpsc::Sender<Queued<T>>>,
}

impl<T: Send + 'static> Batcher<T> {
    fn start(pool: deadpool_postgres::Pool, workers: usize, max: usize, run: BatchFn<T>) -> Self {
        let queues = (0..workers.max(1))
            .map(|_| {
                let (queue, rx) = mpsc::channel(65_536 / workers.max(1));
                tokio::spawn(batch_worker(pool.clone(), rx, max, run.clone()));
                queue
            })
            .collect();
        Batcher { queues }
    }

    /// The worker that owns a product. Multiplicative hashing spreads neighbouring ids
    /// (and so the popular products, wherever they sit) across workers.
    fn owner(&self, product_id: i32) -> usize {
        let h = (product_id as u32).wrapping_mul(0x9E37_79B9);
        ((h as u64 * self.queues.len() as u64) >> 32) as usize
    }

    async fn submit(&self, o: NewOrder) -> Result<T, ApiError> {
        let (reply, result) = oneshot::channel();
        let queue = &self.queues[self.owner(o.product_id)];
        queue.send((o, reply, std::time::Instant::now())).await.map_err(|_| INTERNAL)?;
        result.await.unwrap_or(Err(INTERNAL))
    }
}

async fn batch_worker<T: Send + 'static>(
    pool: deadpool_postgres::Pool,
    mut rx: mpsc::Receiver<Queued<T>>,
    max: usize,
    run: BatchFn<T>,
) {
    let mut buf = Vec::with_capacity(max);
    loop {
        // Waits for at least one order, then takes every order already queued (up to max).
        if rx.recv_many(&mut buf, max).await == 0 {
            return;
        }
        let started = std::time::Instant::now();
        let mut orders = Vec::with_capacity(buf.len());
        let mut replies = Vec::with_capacity(buf.len());
        for (o, reply, queued) in buf.drain(..) {
            diag::max(&diag::QUEUE_MAX_US, started.duration_since(queued));
            orders.push(o);
            replies.push(reply);
        }
        let orders = Arc::new(orders);
        // One retry covers a dropped connection; after that the whole batch fails.
        let results = match run(pool.clone(), orders.clone()).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("batch of {} failed, retrying: {e}", orders.len());
                run(pool.clone(), orders.clone()).await.unwrap_or_else(|e| {
                    eprintln!("batch of {} failed: {e}", orders.len());
                    orders.iter().map(|_| Err(INTERNAL)).collect()
                })
            }
        };
        for (reply, r) in replies.into_iter().zip(results) {
            let _ = reply.send(r); // the client may have gone away
        }
        diag::BATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        diag::max(&diag::BATCH_MAX_US, started.elapsed());
        diag::BATCH_SIZE_MAX.fetch_max(orders.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Places a batch of orders in one transaction, with the same per-order outcomes as
/// `pg_order`: each order is decided in arrival order against the stock left after the
/// orders before it.
async fn pg_order_batch(pool: &deadpool_postgres::Pool, orders: &[NewOrder]) -> BatchResult<Order> {
    let mut t = diag::Phases::new();
    let mut client = pool.get().await.map_err(|e| e.to_string())?;
    t.mark("pool");
    let tx = client.transaction().await.map_err(|e| e.to_string())?;
    t.mark("begin");
    let placed = place_in_tx(&tx, orders, &mut t).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    t.mark("commit");
    t.report_if_slow(orders.len());
    Ok(placed)
}

/// The body of a batch, inside the caller's transaction: reserve stock, then record the
/// orders. Stage 5 runs the two halves in separate services with separate databases.
async fn place_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    orders: &[NewOrder],
    t: &mut diag::Phases,
) -> BatchResult<Order> {
    let prices = reserve_in_tx(tx, orders, t).await?;
    record_in_tx(tx, orders, prices, t).await
}

/// Stock half: lock the products in id order, decide each order in arrival order, decrement
/// stock once per product. Returns each accepted order's unit price.
async fn reserve_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    orders: &[NewOrder],
    t: &mut diag::Phases,
) -> BatchResult<i32> {
    let mut ids: Vec<i32> = orders.iter().map(|o| o.product_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let lock = tx.prepare_cached(BATCH_LOCK).await.map_err(|e| e.to_string())?;
    // product id => (price, stock still available to this batch)
    let mut stock: HashMap<i32, (i32, i64)> = tx
        .query(&lock, &[&ids])
        .await
        .map_err(|e| e.to_string())?
        .iter()
        .map(|r| (r.get(0), (r.get(1), r.get(2))))
        .collect();
    t.mark("lock");

    let mut taken: HashMap<i32, i64> = HashMap::new();
    let outcomes: Vec<Result<i32, ApiError>> = orders
        .iter()
        .map(|o| match stock.get_mut(&o.product_id) {
            None => Err(NOT_FOUND),
            Some((_, left)) if *left < o.quantity as i64 => Err(NO_STOCK),
            Some((price, left)) => {
                *left -= o.quantity as i64;
                *taken.entry(o.product_id).or_default() += o.quantity as i64;
                Ok(*price)
            }
        })
        .collect();
    if !taken.is_empty() {
        let (dec_ids, dec_qty): (Vec<i32>, Vec<i64>) = taken.into_iter().unzip();
        let dec = tx.prepare_cached(BATCH_DECREMENT).await.map_err(|e| e.to_string())?;
        tx.execute(&dec, &[&dec_ids, &dec_qty]).await.map_err(|e| e.to_string())?;
        t.mark("update");
    }
    Ok(outcomes)
}

/// Orders half: insert the accepted orders in one statement, passing refusals through.
async fn record_in_tx(
    tx: &deadpool_postgres::Transaction<'_>,
    orders: &[NewOrder],
    prices: Vec<Result<i32, ApiError>>,
    t: &mut diag::Phases,
) -> BatchResult<Order> {
    let (mut product, mut qty, mut total) = (Vec::new(), Vec::new(), Vec::new());
    for (o, price) in orders.iter().zip(&prices) {
        if let Ok(price) = price {
            product.push(o.product_id);
            qty.push(o.quantity);
            total.push(*price as i64 * o.quantity as i64);
        }
    }
    let mut ids: Vec<i64> = Vec::new();
    if !product.is_empty() {
        let next_ids = tx.prepare_cached(BATCH_IDS).await.map_err(|e| e.to_string())?;
        ids = tx
            .query(&next_ids, &[&(product.len() as i32)])
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|r| r.get(0))
            .collect();
        t.mark("ids");
        let ins = tx.prepare_cached(BATCH_INSERT).await.map_err(|e| e.to_string())?;
        tx.execute(&ins, &[&ids, &product, &qty, &total]).await.map_err(|e| e.to_string())?;
        t.mark("insert");
    }
    let mut next = 0;
    Ok(prices
        .into_iter()
        .map(|price| {
            price.map(|_| {
                let i = next;
                next += 1;
                Order { id: ids[i], product_id: product[i], quantity: qty[i], total_cents: total[i] }
            })
        })
        .collect())
}

// ---------- Asynchronous orders (stage 3) ----------
//
// POST /orders only queues the request: a batch of requests is one INSERT into
// order_requests (one round trip plus one WAL flush, against a placed batch's six round
// trips), and each client gets 202 with its request id once that commit is durable.
// Processors claim pending requests in id order (FOR UPDATE SKIP LOCKED), place them with
// the stage 1 batch logic, and mark each placed or failed, all in one transaction, so a
// request is processed exactly once even if the app dies midway. The cost: 202 means
// "queued", not "placed"; a request can still fail (unknown product, no stock), and
// clients learn the outcome from GET /orders/{request_id}.

async fn pg_accept_batch(pool: &deadpool_postgres::Pool, orders: &[NewOrder]) -> BatchResult<i64> {
    let client = pool.get().await.map_err(|e| e.to_string())?;
    let next = client.prepare_cached(REQUEST_IDS).await.map_err(|e| e.to_string())?;
    let ids: Vec<i64> = client
        .query(&next, &[&(orders.len() as i32)])
        .await
        .map_err(|e| e.to_string())?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let products: Vec<i32> = orders.iter().map(|o| o.product_id).collect();
    let qtys: Vec<i32> = orders.iter().map(|o| o.quantity).collect();
    let ins = client.prepare_cached(REQUEST_INSERT).await.map_err(|e| e.to_string())?;
    // One statement, so one transaction: durable when this returns.
    client.execute(&ins, &[&ids, &products, &qtys]).await.map_err(|e| e.to_string())?;
    Ok(ids.into_iter().map(Ok).collect())
}

/// Claims up to `max` pending requests and settles them in one transaction. Returns how
/// many it settled (0: the queue was empty).
async fn process_requests(
    pool: &deadpool_postgres::Pool,
    max: i64,
    cache: &Option<moka::future::Cache<i32, axum::body::Bytes>>,
) -> Result<usize, String> {
    let mut t = diag::Phases::new();
    let mut client = pool.get().await.map_err(|e| e.to_string())?;
    let tx = client.transaction().await.map_err(|e| e.to_string())?;
    let claim = tx.prepare_cached(REQUEST_CLAIM).await.map_err(|e| e.to_string())?;
    let rows = tx.query(&claim, &[&max]).await.map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(0);
    }
    t.mark("claim");
    let req_ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    let orders: Vec<NewOrder> =
        rows.iter().map(|r| NewOrder { product_id: r.get(1), quantity: r.get(2) }).collect();
    let placed = place_in_tx(&tx, &orders, &mut t).await?;

    let mut status: Vec<i16> = Vec::with_capacity(placed.len());
    let mut order_id: Vec<Option<i64>> = Vec::with_capacity(placed.len());
    let mut error: Vec<Option<String>> = Vec::with_capacity(placed.len());
    for r in &placed {
        match r {
            Ok(o) => {
                status.push(1);
                order_id.push(Some(o.id));
                error.push(None);
            }
            Err((_, msg)) => {
                status.push(2);
                order_id.push(None);
                error.push(Some(msg.to_string()));
            }
        }
    }
    let finish = tx.prepare_cached(REQUEST_FINISH).await.map_err(|e| e.to_string())?;
    tx.execute(&finish, &[&req_ids, &status, &order_id, &error]).await.map_err(|e| e.to_string())?;
    t.mark("finish");
    tx.commit().await.map_err(|e| e.to_string())?;
    t.mark("commit");
    t.report_if_slow(orders.len());
    if let Some(cache) = cache {
        for o in placed.iter().flatten() {
            cache.invalidate(&o.product_id).await; // its stock just changed
        }
    }
    diag::PROCESSED.fetch_add(orders.len() as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(orders.len())
}

async fn request_processor(
    pool: deadpool_postgres::Pool,
    max: i64,
    cache: Option<moka::future::Cache<i32, axum::body::Bytes>>,
) {
    loop {
        match process_requests(&pool, max, &cache).await {
            Ok(0) => tokio::time::sleep(std::time::Duration::from_millis(2)).await,
            Ok(_) => {}
            Err(e) => {
                eprintln!("processing order requests failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

async fn get_order_request(
    State(app): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Db::Pg(pool, _, Some(_)) = &app.db else { return Err(NOT_FOUND) };
    let client = pool.get().await.map_err(internal)?;
    let stmt = client.prepare_cached(REQUEST_GET).await.map_err(internal)?;
    let row = client.query_opt(&stmt, &[&id]).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    let status = match row.get::<_, i16>(0) {
        0 => "pending",
        1 => "placed",
        _ => "failed",
    };
    let order_id: Option<i64> = row.get(1);
    let error: Option<String> = row.get(2);
    Ok(Json(serde_json::json!({ "request_id": id, "status": status, "order_id": order_id, "error": error })))
}

const ORDERS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS orders (
         id          bigserial   PRIMARY KEY,
         product_id  integer     NOT NULL,
         quantity    integer     NOT NULL,
         total_cents bigint      NOT NULL,
         created_at  timestamptz NOT NULL DEFAULT now());
     -- Stage 3: requests queued by POST /orders when ASYNC_ORDERS=1.
     -- status: 0 pending, 1 placed, 2 failed.
     CREATE TABLE IF NOT EXISTS order_requests (
         id          bigserial   PRIMARY KEY,
         product_id  integer     NOT NULL,
         quantity    integer     NOT NULL,
         status      smallint    NOT NULL DEFAULT 0,
         order_id    bigint,
         error       text,
         created_at  timestamptz NOT NULL DEFAULT clock_timestamp(),
         done_at     timestamptz);
     CREATE INDEX IF NOT EXISTS order_requests_pending ON order_requests (id) WHERE status = 0;";

async fn pg_setup(url: &str, pool_size: usize, seed_rows: i32, service: &str) -> deadpool_postgres::Pool {
    use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
    let cfg: tokio_postgres::Config = url.parse().expect("bad DATABASE_URL");
    let mgr = Manager::from_config(
        cfg,
        tokio_postgres::NoTls,
        ManagerConfig { recycling_method: RecyclingMethod::Fast },
    );
    let pool = Pool::builder(mgr).max_size(pool_size).build().expect("pool");

    // Retry until the database accepts connections.
    let client = loop {
        match pool.get().await {
            Ok(c) => break c,
            Err(e) => {
                eprintln!("waiting for postgres: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    };
    // The advisory lock keeps several replicas from seeding at once.
    client.batch_execute("SELECT pg_advisory_lock(42)").await.expect("lock");
    if service != "catalog" {
        client.batch_execute(ORDERS_SCHEMA).await.expect("orders schema");
    }
    if service == "orders" {
        client.batch_execute("SELECT pg_advisory_unlock(42)").await.expect("unlock");
        return pool;
    }
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS products (
                 id          integer PRIMARY KEY,
                 name        text    NOT NULL,
                 description text    NOT NULL,
                 price_cents integer NOT NULL,
                 stock       bigint  NOT NULL);",
        )
        .await
        .expect("schema");
    let count: i64 = client.query_one("SELECT count(*) FROM products", &[]).await.unwrap().get(0);
    if count == 0 {
        eprintln!("seeding {seed_rows} products");
        client
            .execute(
                "INSERT INTO products
                 SELECT g, 'product-' || g, repeat(md5(g::text), 6), 100 + ((g::bigint * 7919) % 100000)::int, 1000000000
                 FROM generate_series(1, $1::int) AS g",
                &[&seed_rows],
            )
            .await
            .expect("seed");
        // Settle the bulk load before any measurement: set hint bits, refresh statistics,
        // and flush it to disk now rather than in a checkpoint during the first test.
        client.batch_execute("VACUUM ANALYZE products").await.expect("vacuum");
        if let Err(e) = client.batch_execute("CHECKPOINT").await {
            eprintln!("CHECKPOINT skipped (needs superuser or pg_checkpoint): {e}");
        }
    }
    client.batch_execute("SELECT pg_advisory_unlock(42)").await.expect("unlock");
    pool
}

// ---------- SQLite ----------

fn lite_err(e: deadpool_sqlite::InteractError) -> ApiError {
    internal(format!("{e:?}"))
}

async fn lite_product(pool: &deadpool_sqlite::Pool, id: i32) -> Result<Product, ApiError> {
    let conn = pool.get().await.map_err(internal)?;
    conn.interact(move |c| {
        let mut stmt = c.prepare_cached(LITE_SELECT_PRODUCT)?;
        stmt.query_row([id], |r| {
            Ok(Product {
                id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                price_cents: r.get(3)?,
                stock: r.get(4)?,
            })
        })
    })
    .await
    .map_err(lite_err)?
    .map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => NOT_FOUND,
        e => internal(e),
    })
}

async fn lite_order(pool: &deadpool_sqlite::Pool, o: NewOrder) -> Result<Order, ApiError> {
    let conn = pool.get().await.map_err(internal)?;
    conn.interact(move |c| -> Result<Order, ApiError> {
        // IMMEDIATE takes the write lock up front, so two writers never deadlock on upgrade.
        let tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(internal)?;
        let price: i32 = {
            let mut reserve = tx.prepare_cached(LITE_RESERVE_STOCK).map_err(internal)?;
            match reserve.query_row(rusqlite::params![o.product_id, o.quantity as i64], |r| r.get(0)) {
                Ok(p) => p,
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    let exists = tx
                        .query_row("SELECT 1 FROM products WHERE id = ?1", [o.product_id], |_| Ok(()))
                        .is_ok();
                    return Err(if exists { NO_STOCK } else { NOT_FOUND });
                }
                Err(e) => return Err(internal(e)),
            }
        };
        let total = price as i64 * o.quantity as i64;
        let id: i64 = tx
            .prepare_cached(LITE_INSERT_ORDER)
            .and_then(|mut s| s.query_row(rusqlite::params![o.product_id, o.quantity, total], |r| r.get(0)))
            .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(Order { id, product_id: o.product_id, quantity: o.quantity, total_cents: total })
    })
    .await
    .map_err(lite_err)?
}

async fn lite_setup(path: &str, pool_size: usize, seed_rows: i32) -> deadpool_sqlite::Pool {
    use deadpool_sqlite::{Config, Hook, HookError, Runtime};
    let sync = match env::var("SQLITE_SYNC").unwrap_or_default().to_uppercase().as_str() {
        "" | "NORMAL" => "NORMAL",
        "FULL" => "FULL",
        other => panic!("SQLITE_SYNC must be NORMAL or FULL, got {other}"),
    };
    eprintln!("sqlite: synchronous={sync}");
    let pool = Config::new(path)
        .builder(Runtime::Tokio1)
        .expect("sqlite config")
        .max_size(pool_size)
        .post_create(Hook::async_fn(move |conn, _| {
            Box::pin(async move {
                conn.interact(move |c| {
                    // WAL: readers never block the writer. synchronous=NORMAL (the default) is
                    // the usual production setting; see SQLITE_SYNC.
                    c.execute_batch(&format!(
                        "PRAGMA journal_mode = WAL;
                         PRAGMA synchronous = {sync};
                         PRAGMA busy_timeout = 5000;
                         PRAGMA cache_size = -65536;"
                    ))
                })
                .await
                .map_err(|e| HookError::message(format!("{e:?}")))?
                .map_err(|e| HookError::message(e.to_string()))
            })
        }))
        .build()
        .expect("sqlite pool");

    let conn = pool.get().await.expect("sqlite connection");
    conn.interact(move |c| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS products (
                 id          INTEGER PRIMARY KEY,
                 name        TEXT    NOT NULL,
                 description TEXT    NOT NULL,
                 price_cents INTEGER NOT NULL,
                 stock       INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS orders (
                 id          INTEGER PRIMARY KEY,
                 product_id  INTEGER NOT NULL,
                 quantity    INTEGER NOT NULL,
                 total_cents INTEGER NOT NULL,
                 created_at  TEXT    NOT NULL DEFAULT CURRENT_TIMESTAMP);",
        )?;
        let count: i64 = c.query_row("SELECT count(*) FROM products", [], |r| r.get(0))?;
        if count == 0 {
            eprintln!("seeding {seed_rows} products");
            c.execute(
                "WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < ?1)
                 INSERT INTO products
                 SELECT n, 'product-' || n, lower(hex(randomblob(96))), 100 + (n * 7919) % 100000, 1000000000
                 FROM g",
                [seed_rows],
            )?;
            c.execute_batch("ANALYZE; PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        Ok::<_, rusqlite::Error>(())
    })
    .await
    .expect("sqlite setup")
    .expect("sqlite setup");
    pool
}

// ---------- HTTP ----------

async fn load_product(db: &Db, id: i32) -> Result<Product, ApiError> {
    match db {
        Db::Pg(p, _, _) => pg_product(p, id).await,
        Db::Lite(p) => lite_product(p, id).await,
    }
}

/// With the stage 2 cache, a hit returns the stored JSON without touching the database or
/// encoding anything; the app's CPU was the read bottleneck. Concurrent misses for the same
/// product share one database query. Errors (such as an unknown id) aren't cached.
///
/// Freshness: a successful order removes its product from the cache (`create_order`), and
/// every entry expires after CACHE_TTL_MS anyway, which bounds staleness from a read racing
/// an order or from orders taken by another app server. Orders always check stock in the
/// database, so a stale read can show old stock but can never oversell.
async fn get_product(
    State(app): State<AppState>,
    Path(id): Path<i32>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], axum::body::Bytes), ApiError> {
    let json = [(axum::http::header::CONTENT_TYPE, "application/json")];
    let Some(cache) = &app.cache else {
        let p = load_product(&app.db, id).await?;
        return Ok((json, serde_json::to_vec(&p).map_err(internal)?.into()));
    };
    diag::READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let body = cache
        .try_get_with(id, async {
            diag::CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = load_product(&app.db, id).await?;
            Ok::<_, ApiError>(axum::body::Bytes::from(serde_json::to_vec(&p).map_err(internal)?))
        })
        .await
        .map_err(|e| *e)?;
    Ok((json, body))
}

async fn create_order(
    State(app): State<AppState>,
    Json(o): Json<NewOrder>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    if o.quantity < 1 {
        return Err((StatusCode::BAD_REQUEST, "quantity must be >= 1"));
    }
    let started = std::time::Instant::now();
    // Stage 3: queue it and answer 202; the processor places it (and updates the cache).
    if let Db::Pg(_, _, Some(acceptor)) = &app.db {
        let id = acceptor.submit(o).await;
        diag::order_done(started.elapsed());
        let body = serde_json::json!({ "request_id": id?, "status": "pending" });
        return Ok((StatusCode::ACCEPTED, Json(body)).into_response());
    }
    let product_id = o.product_id;
    let result = match &app.db {
        Db::Pg(_, Some(b), _) => b.submit(o).await,
        Db::Pg(p, None, _) => pg_order(p, o).await,
        Db::Lite(p) => lite_order(p, o).await,
    };
    diag::order_done(started.elapsed());
    if let (Ok(_), Some(cache)) = (&result, &app.cache) {
        cache.invalidate(&product_id).await; // its stock just changed
    }
    result.map(|order| (StatusCode::CREATED, Json(order)).into_response())
}

// ---------- Diagnostics (DIAG=1) ----------
//
// To locate latency stalls. With DIAG=1, once a second:
//   diag 18:13:34 orders=5021 slow=0 order_max=12.3ms queue_max=4.1ms batches=410
//        batch_max=9.8ms size_max=31 lag_max=0.4ms
// order_*: time inside the order handler (after the request is parsed, until the reply);
// slow counts orders over 50 ms. queue_max: longest wait in a batcher queue. batch_*: one
// batch, from pickup to replies sent. lag_max: how late a 10 ms timer fired, i.e. how long
// the async runtime was unable to run tasks. A batch over 50 ms also logs its phases.
// With the read cache: reads=N cache_hit=P% (share of cached reads served from memory).
// If clients see stalls that none of these show, the time is spent outside the handler
// (network, kernel, HTTP layer).
mod diag {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    static ON: AtomicBool = AtomicBool::new(false);
    pub static ORDERS: AtomicU64 = AtomicU64::new(0);
    pub static SLOW: AtomicU64 = AtomicU64::new(0);
    pub static ORDER_MAX_US: AtomicU64 = AtomicU64::new(0);
    pub static QUEUE_MAX_US: AtomicU64 = AtomicU64::new(0);
    pub static BATCHES: AtomicU64 = AtomicU64::new(0);
    pub static BATCH_MAX_US: AtomicU64 = AtomicU64::new(0);
    pub static BATCH_SIZE_MAX: AtomicU64 = AtomicU64::new(0);
    pub static LAG_MAX_US: AtomicU64 = AtomicU64::new(0);
    pub static READS: AtomicU64 = AtomicU64::new(0);
    pub static PROCESSED: AtomicU64 = AtomicU64::new(0);
    pub static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
    const SLOW_US: u64 = 50_000;

    pub fn max(a: &AtomicU64, d: Duration) {
        a.fetch_max(d.as_micros() as u64, Relaxed);
    }

    pub fn order_done(d: Duration) {
        ORDERS.fetch_add(1, Relaxed);
        if d.as_micros() as u64 > SLOW_US {
            SLOW.fetch_add(1, Relaxed);
        }
        max(&ORDER_MAX_US, d);
    }

    /// Phase timer for one batch; prints the phases if the batch took over 50 ms.
    pub struct Phases {
        start: Instant,
        last: Instant,
        marks: Vec<(&'static str, Duration)>,
    }

    impl Phases {
        pub fn new() -> Self {
            let now = Instant::now();
            Phases { start: now, last: now, marks: Vec::with_capacity(8) }
        }
        pub fn mark(&mut self, name: &'static str) {
            let now = Instant::now();
            self.marks.push((name, now - self.last));
            self.last = now;
        }
        pub fn report_if_slow(&self, size: usize) {
            let total = self.start.elapsed();
            if ON.load(Relaxed) && total.as_micros() as u64 > SLOW_US {
                let phases: Vec<String> =
                    self.marks.iter().map(|(n, d)| format!("{n}={:.1}ms", ms(*d))).collect();
                eprintln!("slow batch {} size={size} total={:.1}ms {}", clock(), ms(total), phases.join(" "));
            }
        }
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }
    fn take_ms(a: &AtomicU64) -> f64 {
        a.swap(0, Relaxed) as f64 / 1000.0
    }
    /// UTC wall clock, HH:MM:SS.mmm, to line up with load generator and VM timestamps.
    fn clock() -> String {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let s = t.as_secs() % 86_400;
        format!("{:02}:{:02}:{:02}.{:03}", s / 3600, s / 60 % 60, s % 60, t.subsec_millis())
    }

    pub fn start() {
        ON.store(true, Relaxed);
        tokio::spawn(async {
            let tick = Duration::from_millis(10);
            let mut last = Instant::now();
            loop {
                tokio::time::sleep(tick).await;
                let now = Instant::now();
                max(&LAG_MAX_US, (now - last).saturating_sub(tick));
                last = now;
            }
        });
        tokio::spawn(async {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            every.tick().await;
            loop {
                every.tick().await;
                let processed = PROCESSED.swap(0, Relaxed);
                let cache = if processed > 0 { format!(" processed={processed}") } else { String::new() };
                let reads = READS.swap(0, Relaxed);
                let misses = CACHE_MISSES.swap(0, Relaxed);
                let cache = if reads > 0 {
                    format!("{cache} reads={reads} cache_hit={:.0}%", 100.0 * (reads - misses.min(reads)) as f64 / reads as f64)
                } else {
                    cache
                };
                eprintln!(
                    "diag {} orders={} slow={} order_max={:.1}ms queue_max={:.1}ms batches={} batch_max={:.1}ms size_max={} lag_max={:.1}ms{cache}",
                    &clock()[..8],
                    ORDERS.swap(0, Relaxed),
                    SLOW.swap(0, Relaxed),
                    take_ms(&ORDER_MAX_US),
                    take_ms(&QUEUE_MAX_US),
                    BATCHES.swap(0, Relaxed),
                    take_ms(&BATCH_MAX_US),
                    BATCH_SIZE_MAX.swap(0, Relaxed),
                    take_ms(&LAG_MAX_US),
                );
            }
        });
    }
}

#[tokio::main]
async fn main() {
    let url = env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:/data/catalog.db".into());
    let pool_size: usize = env::var("POOL_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
    let seed_rows: i32 = env::var("SEED_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);

    if matches!(env::var("DIAG").as_deref(), Ok("1" | "true" | "on")) {
        diag::start();
    }
    let cache = matches!(env::var("READ_CACHE").as_deref(), Ok("1" | "true" | "on")).then(|| {
        let size: u64 = env::var("CACHE_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
        let ttl: u64 = env::var("CACHE_TTL_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
        eprintln!("reads: cached (up to {size} products, {ttl} ms each)");
        moka::future::Cache::builder()
            .max_capacity(size)
            .time_to_live(std::time::Duration::from_millis(ttl))
            .build()
    });

    let service = env::var("SERVICE").unwrap_or_else(|_| "monolith".into());
    if service != "monolith" {
        let app = services::router(&service, &url, pool_size, seed_rows, cache).await;
        return serve(app, &service).await;
    }

    let db = if let Some(path) = url.strip_prefix("sqlite:") {
        Db::Lite(lite_setup(path, pool_size, seed_rows).await)
    } else {
        let pool = pg_setup(&url, pool_size, seed_rows, "monolith").await;
        let batcher = matches!(env::var("ORDER_BATCH").as_deref(), Ok("1" | "true" | "on")).then(|| {
            let max: usize = env::var("BATCH_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(512);
            let workers: usize = env::var("BATCH_WORKERS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
            eprintln!("orders: batched (up to {max} per batch, {workers} worker(s))");
            let run: BatchFn<Order> = Arc::new(|pool, orders| Box::pin(async move { pg_order_batch(&pool, &orders).await }));
            Batcher::start(pool.clone(), workers, max, run)
        });
        let acceptor = matches!(env::var("ASYNC_ORDERS").as_deref(), Ok("1" | "true" | "on")).then(|| {
            let max: usize = env::var("BATCH_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(512);
            let processors: usize = env::var("PROCESSORS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
            eprintln!("orders: asynchronous (requests queued in batches of up to {max}, {processors} processor(s))");
            for _ in 0..processors.max(1) {
                tokio::spawn(request_processor(pool.clone(), max as i64, cache.clone()));
            }
            let run: BatchFn<i64> = Arc::new(|pool, orders| Box::pin(async move { pg_accept_batch(&pool, &orders).await }));
            Batcher::start(pool.clone(), 1, max, run)
        });
        Db::Pg(pool, batcher, acceptor)
    };

    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/products/{id}", get(get_product))
        .route("/orders", post(create_order))
        .route("/orders/{request_id}", get(get_order_request))
        .with_state(Arc::new(App { db, cache }));

    serve(app, if url.starts_with("sqlite:") { "sqlite" } else { "postgres" }).await;
}

async fn serve(app: Router, what: &str) {
    use axum::serve::ListenerExt;
    let port = env::var("PORT").unwrap_or_else(|_| "8080".into());
    // TcpListener::bind queues only 128 connections waiting to be accepted. When a burst of
    // new connections overflows that, the kernel drops them and clients retry after 1 s, 3 s,
    // ... (stage 4: 1,237 drops when 3,000 opened at once). The kernel caps this at
    // net.core.somaxconn, 4096 by default.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind(format!("0.0.0.0:{port}").parse().unwrap()).unwrap();
    let listener = socket.listen(4096).unwrap();
    // Without TCP_NODELAY the kernel may hold back a small second write (Nagle), which
    // matters most for the gateway's streamed responses.
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    eprintln!("listening on :{port} ({what})");
    axum::serve(listener, app).await.unwrap();
}
