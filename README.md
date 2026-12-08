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

Measurements run on Azure VMs so the network between load generator, app and database
is real. Everything is built and debugged locally first (same image, pinned CPUs).

`infra/azure/` (Terraform) creates one private network and the VMs listed in the `vms`
variable: by default one `app` and one `db`, both non-burstable 2-vCPU
(`Standard_D2als_v7`) Ubuntu 24.04 machines with Docker. SSH is open only to your IP;
the VMs reach each other over the private network. A stage scales out by raising a count
and re-applying.

The default fits an Azure Free Trial, which caps a region at 4 vCPUs and can't raise it.
With no `loadgen` VM, the load generator runs on `app-1`, pinned to CPU 1 while the app is
pinned to CPU 0. App-to-database traffic still crosses the real network and the database
has its VM to itself, but **app capacity is measured on 1 vCPU**. With more quota, add
`loadgen = { count = 1, size = "Standard_D2als_v7" }` to `vms`; the scripts then use it
and give the app both CPUs.

```bash
az login                                        # once per machine
bench/cloud.sh up                               # create VMs (shows the plan, asks first)
bench/cloud.sh deploy 00-single-node postgres   # ship the image, start the stage
bench/cloud.sh bench s00-postgres read          # stepped load from the load generator
bench/cloud.sh bench s00-postgres write
bench/cloud.sh down                             # destroy everything: stop paying
```

Results land in `results/` as with local runs, with per-container CPU from the app and
database VMs. **Always run `down` at the end of a session**: the VMs cost credit by the
hour while they exist.

## Stages

| # | Architecture | Bottleneck found | Capacity (read / write) |
|---|---|---|---|
| 0 | one app server + SQLite | reads: app CPU (103% of its 1 vCPU); writes: SQLite's single writer (app CPU only 32%) | 14,426 / 1,917 |
| 0 | one app server + Postgres | not CPU on either side (Postgres ≤ 48%, app ≤ 53% when it failed); suspects below | 10,305 / 1,370 |

Stage 0 cloud run, 2026-12-08: 2 × `Standard_D2als_v7` in eastus, app on 1 vCPU next to the
load generator (see "Where it runs"). Capacity is req/s with p99 ≤ 50 ms. The CPU figures are
`docker stats`, where 100% is one core: Postgres has 2 cores, the app has 1.

Postgres gave out before either CPU did, so its bottleneck is still a hypothesis:

- **Reads** (p99 went from 4.6 ms to 76 ms between 10.3k and 14.4k req/s): most likely
  the app's 16-connection pool. At 14.4k req/s each query has about 1.1 ms of connection
  time, including the network round trip to db-1. To test: raise `POOL_SIZE`.
- **Writes** (p99 went from 21 ms to 115 ms between 1.4k and 1.9k req/s): most likely
  row-lock contention on the most-ordered products (the stock `UPDATE`) combined with
  waiting on each commit's flush to disk. To test: `pg_stat_activity` wait events during a step.

Local preview of stage 0 (laptop, i5-4300U: app on 2 hyperthreads, Postgres on 1, oha on
the sibling hyperthread, so not comparable with cloud numbers):

| Stage 0, local | Reads (req/s) | Writes (req/s) | What gave out |
|---|---|---|---|
| SQLite | 7,522 | 1,502 | app CPU on reads (91%); writes queue behind SQLite's single writer |
| Postgres | 2,742 → 5,373 on rerun | 1,073 | unclear: neither app nor Postgres CPU saturated, and Postgres shares a physical core with oha |

## Running locally

```bash
cd stages/00-single-node && docker compose --profile postgres up --build -d && cd -
LOADGEN_CPU=3 bench/step.sh s00-postgres read
LOADGEN_CPU=3 bench/step.sh s00-postgres write
```

Requires Docker, [oha](https://github.com/hatoo/oha), `jq`, `curl` and Python 3. Cloud runs also need
[mise](https://mise.jdx.dev) (pins Terraform via `mise.toml`) and the Azure CLI.
