//! Catalog service for the scaling experiment.
//!
//! GET  /products/{id}  read one product
//! POST /orders         {"product_id": i32, "quantity": i32}: decrement stock and insert an
//!                      order in one transaction
//! GET  /health
//!
//! DATABASE_URL picks the backend: `postgres://...` or `sqlite:/path/to/file.db`.
//! SQLITE_SYNC is `NORMAL` (default: commits survive an app crash, not a power loss) or
//! `FULL` (every commit waits for the disk, as Postgres does).

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{env, sync::Arc};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const SELECT_PRODUCT: &str =
    "SELECT id, name, description, price_cents, stock FROM products WHERE id = $1";
const RESERVE_STOCK: &str =
    "UPDATE products SET stock = stock - $2 WHERE id = $1 AND stock >= $2 RETURNING price_cents";
const INSERT_ORDER: &str =
    "INSERT INTO orders (product_id, quantity, total_cents) VALUES ($1, $2, $3) RETURNING id";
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

#[derive(Deserialize)]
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
    Pg(deadpool_postgres::Pool),
    Lite(deadpool_sqlite::Pool),
}

type AppState = Arc<Db>;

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

async fn pg_setup(url: &str, pool_size: usize, seed_rows: i32) -> deadpool_postgres::Pool {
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
    client
        .batch_execute(
            "SELECT pg_advisory_lock(42);
             CREATE TABLE IF NOT EXISTS products (
                 id          integer PRIMARY KEY,
                 name        text    NOT NULL,
                 description text    NOT NULL,
                 price_cents integer NOT NULL,
                 stock       bigint  NOT NULL);
             CREATE TABLE IF NOT EXISTS orders (
                 id          bigserial   PRIMARY KEY,
                 product_id  integer     NOT NULL,
                 quantity    integer     NOT NULL,
                 total_cents bigint      NOT NULL,
                 created_at  timestamptz NOT NULL DEFAULT now());",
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

async fn get_product(State(db): State<AppState>, Path(id): Path<i32>) -> Result<Json<Product>, ApiError> {
    match &*db {
        Db::Pg(p) => pg_product(p, id).await,
        Db::Lite(p) => lite_product(p, id).await,
    }
    .map(Json)
}

async fn create_order(
    State(db): State<AppState>,
    Json(o): Json<NewOrder>,
) -> Result<(StatusCode, Json<Order>), ApiError> {
    if o.quantity < 1 {
        return Err((StatusCode::BAD_REQUEST, "quantity must be >= 1"));
    }
    match &*db {
        Db::Pg(p) => pg_order(p, o).await,
        Db::Lite(p) => lite_order(p, o).await,
    }
    .map(|order| (StatusCode::CREATED, Json(order)))
}

#[tokio::main]
async fn main() {
    let url = env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:/data/catalog.db".into());
    let pool_size: usize = env::var("POOL_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
    let seed_rows: i32 = env::var("SEED_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);

    let db = if let Some(path) = url.strip_prefix("sqlite:") {
        Db::Lite(lite_setup(path, pool_size, seed_rows).await)
    } else {
        Db::Pg(pg_setup(&url, pool_size, seed_rows).await)
    };

    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/products/{id}", get(get_product))
        .route("/orders", post(create_order))
        .with_state(Arc::new(db));

    let port = env::var("PORT").unwrap_or_else(|_| "8080".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.unwrap();
    eprintln!("listening on :{port} ({})", if url.starts_with("sqlite:") { "sqlite" } else { "postgres" });
    axum::serve(listener, app).await.unwrap();
}
