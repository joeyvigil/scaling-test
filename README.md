# scaling-test

Start with one Axum server and one database, load it until something breaks, add the
piece of architecture that fixes that bottleneck, and repeat. Each stage is kept so it
can be rerun.

## The app

A small product catalog (`app/`, Rust + Axum), backed by SQLite or Postgres
(`DATABASE_URL=sqlite:/path` or `postgres://…`):

| Endpoint | Work |
|---|---|
| `GET /products/{id}` | read one of 1M products (~300 bytes each) |
| `POST /orders` | one transaction: reserve stock (`UPDATE … WHERE stock >= qty`), insert the order |
| `GET /health` | liveness |

Traffic is Zipf-skewed (s = 0.99, as in YCSB): the top 1% of products get about 70% of
requests, so caching and hot-row contention behave the way they do in real catalogs.

## Method

`bench/step.sh LABEL read|write` offers a fixed request rate (open model, latency-corrected)
and raises it by 1.4× per step until a step misses the target:

- p99 latency above **50 ms**,
- more than **1%** errors, or
- achieved rate below 95% of the offered rate.

**Capacity** is the last rate that passed. During each step it samples CPU per container,
which is how a stage's bottleneck gets identified.

Databases keep production durability (Postgres `fsync` on; SQLite WAL with
`synchronous=NORMAL`).

## Where it runs

Measurements are meant for cloud VMs (Azure), created per session with Terraform and
destroyed afterward, so the network between app, database and load generator is real.
Everything is built and debugged locally first, with the same compose files and pinned
CPUs.

## Stages

| # | Architecture | Bottleneck found | Capacity (read / write) |
|---|---|---|---|
| 0 | one app server + one database (SQLite or Postgres) | – | – |

## Running locally

```bash
cd stages/00-single-node && docker compose --profile postgres up --build -d && cd -
LOADGEN_CPU=3 bench/step.sh s00-postgres read
LOADGEN_CPU=3 bench/step.sh s00-postgres write
```

Requires Docker, [oha](https://github.com/hatoo/oha), `jq`, `curl` and Python 3.
