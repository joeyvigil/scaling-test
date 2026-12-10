//! Stage 5: the same app split into services, to measure what the split costs.
//!
//!   gateway   public entry: forwards /products to a catalog and /orders to an orders service
//!   catalog   owns `products` (its own database): GET /products/{id} with the read cache,
//!             POST /reserve and POST /release for the orders service
//!   orders    owns `orders` (its own database): POST /orders, calling the catalog for stock
//!
//! CATALOG_URLS and ORDERS_URLS list instances, comma separated, used in turn.
//!
//! Orders are batched as in stage 1, and a batch reserves its stock in one call, so the
//! split costs one HTTP call and one extra commit per batch, not per order.
//!
//! What the monolith gets from one transaction has to be rebuilt here, and only partly is:
//! if recording the orders fails after stock was reserved, the reservation is released by a
//! second call. A crash between the two, or a reserve call whose answer is lost, leaves
//! stock reserved with no order. Closing that gap takes a durable record of each pending
//! reservation (a saga or outbox), which isn't implemented.

use crate::*;
use axum::{body::Body, extract::Request, response::{IntoResponse, Response}};
use hyper_util::{client::legacy::{Client, connect::HttpConnector}, rt::TokioExecutor};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Instances of one service, called round-robin over kept-alive connections.
struct Upstream {
    client: Client<HttpConnector, Body>,
    urls: Vec<String>,
    next: AtomicUsize,
}

impl Upstream {
    fn from_env(var: &str) -> Arc<Self> {
        let urls: Vec<String> = env::var(var)
            .unwrap_or_else(|_| panic!("{var} must list this service's upstreams"))
            .split(',')
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .collect();
        let mut tcp = HttpConnector::new();
        tcp.set_nodelay(true);
        Arc::new(Upstream { client: Client::builder(TokioExecutor::new()).build(tcp), urls, next: AtomicUsize::new(0) })
    }

    async fn send(&self, path: &str, mut req: Request) -> Result<Response, String> {
        let url = &self.urls[self.next.fetch_add(1, Relaxed) % self.urls.len()];
        *req.uri_mut() = format!("{url}{path}").parse().map_err(|e| format!("{e}"))?;
        // Applies to the caller's connection, not to the one used here.
        req.headers_mut().remove(axum::http::header::CONNECTION);
        self.client.request(req).await.map(|r| r.map(Body::new)).map_err(|e| format!("{url}{path}: {e}"))
    }

    async fn post_json<T: serde::de::DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, String> {
        let req = Request::post("/")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(body).map_err(|e| e.to_string())?))
            .map_err(|e| e.to_string())?;
        let res = self.send(path, req).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("{path}: {status}"));
        }
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }
}

pub async fn router(
    service: &str,
    url: &str,
    pool_size: usize,
    seed_rows: i32,
    cache: Option<moka::future::Cache<i32, axum::body::Bytes>>,
) -> Router {
    match service {
        "gateway" => {
            let (catalog, orders) = (Upstream::from_env("CATALOG_URLS"), Upstream::from_env("ORDERS_URLS"));
            let forward = |to: Arc<Upstream>| {
                move |req: Request| async move {
                    let path = req.uri().path().to_string();
                    to.send(&path, req).await.unwrap_or_else(|e| {
                        eprintln!("gateway: {e}");
                        StatusCode::BAD_GATEWAY.into_response()
                    })
                }
            };
            Router::new()
                .route("/health", get(|| async { "ok" }))
                .route("/products/{id}", get(forward(catalog)))
                .route("/orders", post(forward(orders)))
        }
        "catalog" => {
            let pool = pg_setup(url, pool_size, seed_rows, service).await;
            Router::new()
                .route("/health", get(|| async { "ok" }))
                .route("/products/{id}", get(get_product))
                .route("/reserve", post(reserve))
                .route("/release", post(release))
                .with_state(Arc::new(App { db: Db::Pg(pool, None, None), cache }))
        }
        "orders" => {
            let catalog = Upstream::from_env("CATALOG_URLS");
            let pool = pg_setup(url, pool_size, seed_rows, service).await;
            let max: usize = env::var("BATCH_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(512);
            let run: BatchFn<Order> = Arc::new(move |pool, orders| {
                let catalog = catalog.clone();
                Box::pin(async move { Ok(place_via_catalog(&pool, &catalog, &orders).await) })
            });
            let batcher = Batcher::start(pool.clone(), 1, max, run);
            Router::new()
                .route("/health", get(|| async { "ok" }))
                .route("/orders", post(create_order))
                .with_state(Arc::new(App { db: Db::Pg(pool, Some(batcher), None), cache: None }))
        }
        other => panic!("SERVICE must be monolith, catalog, orders or gateway, got {other}"),
    }
}

/// One order's answer from POST /reserve: its unit price, or why it was refused.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reserved {
    Price(i32),
    NoStock,
    NotFound,
}

fn pool_of(app: &App) -> Result<&deadpool_postgres::Pool, ApiError> {
    match &app.db {
        Db::Pg(pool, _, _) => Ok(pool),
        Db::Lite(_) => Err(INTERNAL),
    }
}

async fn reserve(State(app): State<AppState>, Json(orders): Json<Vec<NewOrder>>) -> Result<Json<Vec<Reserved>>, ApiError> {
    let mut t = diag::Phases::new();
    let mut client = pool_of(&app)?.get().await.map_err(internal)?;
    let tx = client.transaction().await.map_err(internal)?;
    t.mark("begin");
    let prices = reserve_in_tx(&tx, &orders, &mut t).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    t.mark("commit");
    t.report_if_slow(orders.len());
    if let Some(cache) = &app.cache {
        for (o, _) in orders.iter().zip(&prices).filter(|(_, p)| p.is_ok()) {
            cache.invalidate(&o.product_id).await; // its stock just changed
        }
    }
    Ok(Json(
        prices
            .into_iter()
            .map(|p| match p {
                Ok(price) => Reserved::Price(price),
                Err(e) if e == NO_STOCK => Reserved::NoStock,
                Err(_) => Reserved::NotFound,
            })
            .collect(),
    ))
}

/// Puts reserved stock back.
async fn release(State(app): State<AppState>, Json(orders): Json<Vec<NewOrder>>) -> Result<Json<bool>, ApiError> {
    let mut back: std::collections::BTreeMap<i32, i64> = Default::default();
    for o in &orders {
        *back.entry(o.product_id).or_default() -= o.quantity as i64;
    }
    let (ids, qty): (Vec<i32>, Vec<i64>) = back.into_iter().unzip();
    let mut client = pool_of(&app)?.get().await.map_err(internal)?;
    let tx = client.transaction().await.map_err(internal)?;
    tx.query(BATCH_LOCK, &[&ids]).await.map_err(internal)?; // same lock order as reserve
    tx.execute(BATCH_DECREMENT, &[&ids, &qty]).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    if let Some(cache) = &app.cache {
        for id in &ids {
            cache.invalidate(id).await;
        }
    }
    Ok(Json(true))
}

/// A batch in the orders service. Never reports the batch itself as failed, because the
/// batcher would retry it and could reserve the stock twice.
async fn place_via_catalog(
    pool: &deadpool_postgres::Pool,
    catalog: &Upstream,
    orders: &[NewOrder],
) -> Vec<Result<Order, ApiError>> {
    let failed = || orders.iter().map(|_| Err(INTERNAL)).collect();
    let mut t = diag::Phases::new();
    let reserved: Vec<Reserved> = match catalog.post_json("/reserve", &orders).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("reserving stock for {} orders failed: {e}", orders.len());
            return failed();
        }
    };
    t.mark("reserve");
    let prices: Vec<Result<i32, ApiError>> = reserved
        .into_iter()
        .map(|r| match r {
            Reserved::Price(p) => Ok(p),
            Reserved::NoStock => Err(NO_STOCK),
            Reserved::NotFound => Err(NOT_FOUND),
        })
        .collect();
    let to_release: Vec<&NewOrder> =
        orders.iter().zip(&prices).filter(|(_, p)| p.is_ok()).map(|(o, _)| o).collect();
    if to_release.is_empty() {
        return prices.into_iter().map(|p| p.and(Err(INTERNAL))).collect();
    }
    match record(pool, orders, prices, &mut t).await {
        Ok(placed) => {
            t.report_if_slow(orders.len());
            placed
        }
        Err(e) => {
            eprintln!("recording {} orders failed, releasing their stock: {e}", to_release.len());
            if let Err(e) = catalog.post_json::<bool>("/release", &to_release).await {
                eprintln!("STOCK LEAK: {} orders' stock stays reserved: {e}", to_release.len());
            }
            failed()
        }
    }
}

async fn record(
    pool: &deadpool_postgres::Pool,
    orders: &[NewOrder],
    prices: Vec<Result<i32, ApiError>>,
    t: &mut diag::Phases,
) -> BatchResult<Order> {
    let mut client = pool.get().await.map_err(|e| e.to_string())?;
    let tx = client.transaction().await.map_err(|e| e.to_string())?;
    t.mark("begin");
    let placed = record_in_tx(&tx, orders, prices, t).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    t.mark("commit");
    Ok(placed)
}
