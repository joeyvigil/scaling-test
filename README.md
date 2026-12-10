# scaling-test

Start with one Axum server and one database, load it until something breaks, add the
piece of architecture that fixes that bottleneck, and repeat. Each stage is kept so it
can be rerun.

This is a performance experiment, not production code: there is no authentication, no TLS
between app and database, and the database password is a hardcoded test value.

## Results at a glance

Two 2-vCPU Azure VMs (`Standard_D2als_v7`): one runs the app (on 1 vCPU) next to the load
generator, the other runs Postgres. Those two vCPUs are hyperthreads of one physical core,
so in stages 0–3 the app and the load generator competed for the same core, and the read
figures probably understate the app. Capacity is the highest request rate held with p99 at
or under 50 ms and under 1% errors. Every order is durable (on disk) before the app
confirms it.

| Stage | Architecture | Reads (req/s) | Writes (req/s) |
|---|---|---|---|
| 0 | one app server + Postgres | 28,274 | 1,917 |
| 1 | + orders committed in batches, Postgres on an uncached data disk, WAL segments reused | 34,692 | 6,934 |
| **2** | **+ in-memory read cache, kernel writeback tuned on the db VM** | **69,773** | **11,562** |
| 3 | + asynchronous orders (`202` once queued, placed in the background) | 69,773 | 6,612 accepted |

Stages 4 and 5 use other VMs (two app servers with one whole core each, the same database
size) and a load generator in another region, so compare these rows only with each other:

| Stages 4–5 | Reads (req/s) | Writes (req/s) |
|---|---|---|
| one app server | 38,145–47,681 | – |
| **two app servers, whole app on each** (stage 4) | **116,407** | **11,942** |
| same two servers, split into services behind a gateway (stage 5) | 38,145 | 9,952 |
| same, without the gateway | 93,126 | 9,952 |

A second server scales reads about linearly and does nothing for writes, which meet in the
same database. Splitting the app into microservices on the same hardware cut reads to a
third, almost all of it the gateway's extra hop, and made stock and orders drift apart when
a service crashed.

Stage 6 is a different app, a chat server (`chat/`), on one of those small app servers (1
core, 2 GB): **100,000 open connections**, or with 50,000 open, **6,000 messages/s**
delivered 36,000 times a second, each saved to disk first.

**On one app server, stage 2 is the recommended configuration** (`bench/cloud.sh deploy 02-read-cache
postgres`). Stage 3 replies about twice as fast but carries ~40% less write load, because
its queue lives on the same database and disk it was meant to protect; it stays as a
measured trade-off (details below). SQLite, measured in stage 0, reached 14,426 reads and
1,917 writes per second with relaxed durability, and below 200 writes/s once every commit
had to reach the disk.

At the top rates nothing was saturated except, on reads, the shared app VM: at 11,562
writes/s Postgres used ~17% CPU and its disk was 26% busy; at ~70,000 reads/s the load
generator's core was 85–88% busy.

## What we learned

- **The bottlenecks were mostly configuration, not architecture.** In order: the app's
  connection pool (16 → 64), Azure's host cache on the database disk, Postgres creating new
  WAL files on a fresh database, and the kernel's 30-second writeback bursts. None would
  have been fixed by splitting the app into services.
- **Batching is the big write lever.** One commit (and one disk flush) per batch instead of
  per order took writes from 1,917 to 6,934 req/s before any disk tuning.
- **A small cache goes a long way on skewed traffic.** With 10 s expiry, 93% of reads were
  served from memory, doubling read capacity and taking Postgres from 89% to 27% CPU.
- **Textbook patterns need measuring.** A single SQLite writer, partitioned batch workers
  and asynchronous orders all sounded like wins and weren't, here. Each is recorded with
  the reason.
- **Measure the measurement.** A tight `docker stats` loop tripled p95 latency, a
  15-second warm-up made every first step look slow, and in stage 4 too many connections
  plus a sampler on a one-core server hid half of its read capacity. All were caught only
  by testing the benchmark itself.
- **At the top, serving small reads is mostly network work.** With a core full, about 70%
  of it was the kernel moving packets. That's why an extra hop (a gateway, a service call)
  costs far more than the few lines of code it runs.
- **Library defaults are sized for someone else.** The WebSocket library's 128 KB read buffer
  per connection capped the chat server below 10,000 connections; 4 KB gave 100,000. The
  web server's default connection queue and the first pool size were the same story.
- **Find the cause before fixing.** The "~200 ms stall" was blamed in turn on the
  sampler, the load generator, step starts and the app; per-phase timing in the app
  (`DIAG=1`), Postgres wait events (`PGWAITS=1`) and per-second disk stats eventually
  located it in commit flushes and then the kernel's writeback.

## Capacity in practice

Rough estimates, assuming the endpoints stay this simple and peaks are run at about half
of measured capacity (~35,000 reads/s, ~6,000 writes/s):

- **Chat app, 1 million users** (25% active daily, 50 messages each): ~700 messages/s at
  peak and 25–50k open connections. Stage 6 measured this on one 1-core, 2 GB server: it
  carried that load at 10% CPU. Open connections, limited by memory, run out first, at
  roughly 2–4 million users; messages at about 8 million. Storage is 214 bytes a message, so
  ~2.7 GB a day: the 64 GB data disk fills in about three weeks.
- **Store, 10 million users** (5% active daily, ~60 product lookups each, 2–3% buy):
  ~3,500 reads/s at a 10× sale peak and tens of orders per second, a few percent of
  capacity.

What would break first in practice: heavier queries (search, joins, reports cost 10–100×
a single-row read), data outgrowing the database VM's 4 GB of memory, and availability:
one app server and one database means one failure stops everything.

## Going further

The Azure Free Trial caps vCPUs at 4 and refuses increases, but that cap is *per region*,
and 1-vCPU non-burstable sizes exist (an earlier version of this README wrongly said
scale-out didn't fit). Moving the load generator to a second region makes room:

- **more app servers behind a load balancer**, for reads and availability: done, stage 4
  (`stages/04-two-app-servers`, `LAYOUT=two-apps`);
- **microservices**: done, stage 5 (`stages/05-microservices`);
- **a second chat server**, which needs a way to pass messages between servers (such as
  Redis or Postgres notifications), since each only knows its own connections;
- **read replicas**, for database reads and failover;
- **sharding**, once one database can't take the writes;
- **a separate queue (e.g. Kafka) or slow downstream work**, the conditions under which
  stage 3's asynchronous orders would pay off.

`infra/azure` scales by raising a VM count or placing a role in another region (see "Where
it runs").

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

**Capacity** is the last rate that passed. A run first warms up for 60 s at the starting
rate; during each step the benchmark samples CPU (per container locally, per VM in the
cloud) and the load
generator's core every second, which is how a stage's bottleneck gets identified. `PGWAITS=1` also records Postgres
wait events and disk stats; `DIAG=1` makes the app log per-second timings.

Databases keep production durability (Postgres `fsync` on; SQLite WAL with
`synchronous=NORMAL`, or `SQLITE_SYNC=FULL` to wait for the disk on every commit).

## Where it runs

Measurements run on Azure VMs so the network between load generator, app and database
is real. Everything is built and debugged locally first (same image, pinned CPUs).

`infra/azure/` (Terraform) creates one private network and the VMs listed in the `vms`
variable: by default one `app` and one `db`, both non-burstable 2-vCPU
(`Standard_D2als_v7`) Ubuntu 24.04 machines with Docker. SSH is open only to your IP;
the VMs reach each other over the private network. A stage scales out by raising a count
and re-applying. Database VMs also get a Premium SSD data disk without host caching for
Postgres (mounted at `/data`) and write dirty file data after 5 s instead of 30 s; both came
out of the stage 1–2 findings.

An Azure Free Trial allows 4 vCPUs and 3 public IPs per region and can't raise that. The
default layout uses one region. With no `loadgen` VM, the load generator runs on `app-1`, pinned to CPU 1 while the app is
pinned to CPU 0. App-to-database traffic still crosses the real network and the database
has its VM to itself, but **app capacity is measured on 1 vCPU**, a hyperthread of the core
the load generator is also using.

`LAYOUT=two-apps bench/cloud.sh up` (`infra/azure/layouts/two-apps.tfvars`) creates two
1-vCPU app servers (`Standard_F1als_v7`, a whole core each) and the database in the main
region, behind a private Azure load balancer, and a 4-vCPU load generator in `eastus2`. The
two regions' networks are peered. Two things to know when comparing numbers: requests cross
regions, which adds latency, and that traffic is billed per GB.

```bash
az login                                        # once per machine
bench/cloud.sh plan                             # preview without creating anything
bench/cloud.sh up                               # create VMs (shows the plan, asks first)
bench/cloud.sh deploy 02-read-cache postgres    # ship the image, start a stage
bench/cloud.sh bench s02 read                   # stepped load from the load generator
bench/cloud.sh bench s02 write
bench/cloud.sh down                             # destroy everything: stop paying
```

Results land in `results/` as with local runs, with whole-VM CPU from the app and
database VMs. **Always run `down` at the end of a session**: the VMs cost credit by the
hour while they exist.

## Stages in detail

| # | Architecture | Bottleneck found | Capacity (read / write) |
|---|---|---|---|
| 0 | one app server + SQLite | reads: app CPU (103% of its 1 vCPU); writes: SQLite's single writer (app CPU only 32%) | 14,426 / 1,917 |
| 0 | one app server + Postgres (pool 64) | reads: app CPU (its 1 vCPU) once the pool stopped limiting; writes: the db disk, flushing each commit to the write-ahead log | 28,274 / 1,917 |
| 1 | stage 0 Postgres + orders committed in batches (`ORDER_BATCH=1`, 1 worker); Postgres on an uncached data disk with `min_wal_size=2GB` | writes: nothing saturated at 6,934 (all CPUs under 21%, disk 29% busy); the next step failed on ~100 ms commit stalls every ~30.7 s, since traced to kernel writeback and fixed (see stage 2, where writes reach 11,562) | 34,692 (same-VM baseline for stage 2) / 6,934 |
| 2 | stage 1 + an in-memory read cache in the app (`READ_CACHE=1`, 10 s expiry); db VM writes dirty data after 5 s | reads: 93% served from the cache; at ~70–80k the load generator (sharing app-1) reaches 85–88% of its core. Writes: nothing saturated at 11,562 (CPUs ≤ 34%, disk 26% busy); at 13,296 the pre-generated WAL runs out and new segments stall commits (`IO:WalInitSync`) | **69,773** / **11,562** |
| 3 | stage 2 + asynchronous orders (`ASYNC_ORDERS=1`): 202 once the request is durably queued in Postgres, placed by a background processor | writes: accepting is the limit, because every order is now written twice (queue insert, then processing and a queue-row update) on the same database and disk; Postgres does ~2× the work per order | (unchanged) / 6,612 accepted (sync on the same VMs: 11,562) |
| 4 | stage 2's app on two 1-vCPU servers behind an Azure load balancer (other VMs, load from another region) | reads: app server CPU, ~70% of it kernel networking; writes: WAL-segment stalls, which also block the other server through row locks | **116,407** / 11,942 (one server: 38,145–47,681 / –) |
| 5 | stage 4's hardware with the app split into gateway, catalog and orders services, two databases | reads: app server CPU, spent three times over on network hops; writes: the same WAL stalls, reached one step earlier | 38,145 / 9,952 (no gateway: 93,126 / 9,952) |
| 6 | a chat server (`chat/`) on one 1-core, 2 GB VM, with stage 1's batching and Postgres setup | connections: memory, ~11 KB each; large rooms: CPU, all of it delivering; small rooms: p99 at 74% CPU, cause not found | 100,000 connections; 6,000 messages/s |

Stage 0 cloud runs, 2026-12-08: 2 × `Standard_D2als_v7` in eastus, app on 1 vCPU next to the
load generator (see "Where it runs"). Capacity is req/s with p99 ≤ 50 ms. The CPU figures are
`docker stats`, where 100% is one core: Postgres has 2 cores, the app has 1.

**How the Postgres bottlenecks were found** (`PGWAITS=1`, which records Postgres wait events
and `iostat` on db-1; raw data in `results/*-s00-diag-*`):

- **Reads were limited by the app's connection pool.** With 16 connections, capacity was
  10,305 req/s (14,426 on a rerun, at p99 47 ms), and neither CPU was busy. Postgres's
  active connections were almost all in `Client:ClientRead`, waiting for the app to send
  the next query. With `POOL_SIZE=64`, capacity rose to **28,274 req/s** (p99 6 ms), with
  the app at its 1-vCPU limit. Postgres's default pool is now 64. Beyond about 28k req/s, the
  app and the load generator (1 vCPU each, sharing app-1) both near their limits, so this
  layout can't push reads meaningfully further.
- **Writes are limited by the db-1 disk flushing each commit.** In every passing step,
  commits mostly waited on `LWLock:WALWrite` and `IO:WalSync` (waiting for the write-ahead
  log to reach the disk), and the disk was about 96% busy at about 900 flushes/s, around
  1.2 ms each. A bigger pool helped (1,370 → 1,917 req/s) because more commits share each
  flush. Once flushes fall behind, orders on the most popular products queue behind each
  other's row locks, which are held until commit: `Lock:transactionid` jumped from under
  70 to over 1,700 samples at the failing step. Row locks amplify the problem; the disk
  causes it.
- One anomaly: the pool-16 write rerun failed at its first step (700 req/s, p99 334 ms)
  while flush waits dominated, although the earlier pool-16 run passed 1,370. It ran right
  after a fresh 1M-row load, so background disk work (likely a checkpoint) is the probable
  cause. Not yet confirmed.

**Stage 1, batched writes** (cloud, 2026-12-09; raw data in `results/*-s01-*`). A worker
commits every order that queued during the previous commit in one transaction (see
`pg_order_batch` in `app/src/main.rs`), so a batch's orders share one WAL flush.

| Writes | Capacity | p99 at 3,756 req/s | Postgres CPU | Waits (share of samples) | Disk |
|---|---|---|---|---|---|
| stage 0, unbatched | 1,917 | – (failed at 2,683) | 36% at failure | flush waits, then row locks | ~96% busy |
| stage 1, 1 worker | **3,756** | 19 ms | 15–17% | `IO:WalSync` 83% | 32% busy, ~290 w/s |
| stage 1, 4 workers | 3,756 | 45 ms | 23–32% | row locks 49%, flush 45% | 65% busy |

- Batching doubled write capacity, and Postgres does less than half the work per order.
- With one worker, the disk is no longer the limit (32% busy). The worker is: it waits for
  each batch's flush before starting the next, so p99 stays flat at about 18 ms until the
  queue can't drain, between 3,756 and 5,258 req/s.
- Four workers overlap their flushes (disk 65% busy) but gain nothing. Their batches share
  the popular products, so they queue on each other's row locks (`Lock:transactionid`,
  `Lock:tuple`) and latency is worse at every rate. One worker stays the default.
- Next idea: give each worker its own share of the products (route by `product_id`), so
  flushes overlap without batches ever competing for the same rows.

**Stage 1, partitioned workers** (cloud, 2026-12-09; `results/*-s01-part-*`). With
`BATCH_WORKERS` > 1, each worker owns a share of the products (hash of `product_id`), so
workers never lock the same rows. This run used a 60 s warm-up, now the default (see below).

| Workers | Capacity | p99 at 3,756 req/s | Disk busy | Main wait |
|---|---|---|---|---|
| 1 | 3,756 | 10.7 ms | 72% | `IO:WalSync` 89% |
| 2 | 3,756 | 13.2 ms | 93% | `IO:WalSync` 57%, `LWLock:WALWrite` 37% |
| 4 | 3,756 | 14.6 ms | 94% | `LWLock:WALWrite` 62%, `IO:WalSync` 31% |

- Partitioning removed the row-lock waits, but capacity didn't move. More workers mean
  smaller batches, so the same orders take more flushes: the disk gets busier for nothing.
  One worker stays the default.
- All three fail at 5,258 req/s the same way. Median latency stays at 4–6 ms and the 95th
  percentile at 9–12 ms, but about 2% of requests are spread evenly between 40 and 200 ms,
  with a maximum of about 200 ms. That looks like a periodic stall of about 200 ms, and
  because it is identical for every worker count, it is outside the batcher. Suspects: the
  load generator (1 vCPU on app-1, its CPU not measured), the `docker stats`-over-SSH
  sampler running on the same VM, or the disk.
- Warm-up: with the old 15 s warm-up, the first step after a fresh deploy came out 3–5×
  high (p99 48–76 ms where later steps gave 9–19 ms). The stage 1 run above used it, so its
  p99s are probably high; with 60 s, 1 worker gives 10.7 ms at 3,756 req/s instead of 19 ms.

**Hunting the ~200 ms stall** (cloud, 2026-12-09; `results/*-s01-stall-*`). Stage 1 with 1
worker, steps 1.15× apart from 3,000 req/s, run three times with different CPU sampling.
Every run also records the load generator's core.

| Sampling | p95 / p99 at 3,000–3,449 req/s | At 3,966 req/s | Load generator core (max) |
|---|---|---|---|
| `docker stats` back to back (the old default) | 34–35 / 48–49 ms | p99 75 ms, max 191 ms | 50% |
| every 5 s (`STATS_INTERVAL`, now the default) | 10.4–10.5 / 12.4–12.8 ms | p99 69 ms, max 190 ms | 43% |
| none (`STATS=none`) | 10.4–10.5 / 12.3–12.7 ms | p99 72 ms, max 192 ms | 17% |

- The back-to-back sampler distorted results: it tripled p95 at moderate load. Sampling
  every 5 s is indistinguishable from not sampling. Earlier stages' latencies were measured
  with the old sampler, so they are probably somewhat high; their capacities held up.
- The stall is not the sampler and not the load generator: with no sampling at all, and the
  load generator's core under 50% busy, 3,966 req/s still fails with a ~190 ms maximum.
  Stage 1's write capacity is between 3,449 and 3,966 req/s (3,756 passed on other VMs).
- It probably isn't Postgres either. In the earlier 1-worker run with `PGWAITS=1`, Postgres
  never had more than 2 queries active, and the disk's worst second averaged ~10 ms per
  write. So the stall is most likely before orders reach Postgres (the app's queue, pool or
  runtime, or the network). This is unconfirmed: Postgres was sampled every 0.5 s.

**The stall located** (cloud, 2026-12-09; `results/*-s01-diag-*`, app log in
`app-app-1.log`). With `DIAG=1` the app logs per-second timings and the phases of any batch
over 50 ms. This VM pair failed already at 3,000 req/s (p99 88 ms, max 255 ms).

- The app sees the same stalls as the load generator (its slowest order at 15:41:31 took
  255 ms, the client's maximum), so nothing is lost in the network or HTTP layer.
- The app is never starved: the async runtime's timer lag stayed at 2–4 ms.
- In every slow batch, the commit is the slow phase: 94% of the time on average. The worst
  batch took 171 ms, 167 ms of it in `COMMIT`; every other phase (pool, begin, lock, update,
  ids, insert) took ~0.8 ms, about one network round trip. Postgres was in `IO:WalSync`,
  and some seconds averaged 20–52 ms per disk write against ~1.2 ms normally.
- So the stall is the write-ahead-log flush on db-1. Likely cause: Postgres keeps its data
  on the VM's OS disk, which has Azure host caching set to `ReadWrite`
  (`infra/azure/main.tf`); a flush must then push through the host cache, and Azure advises
  a separate data disk without host caching for database logs. Not yet tested.

**Uncached data disk for Postgres** (cloud, 2026-12-09; `results/*-s01-disk-*`). The db VM
now gets a Premium SSD data disk attached with `caching = None`, mounted at `/data`, and
Postgres keeps its data there.

| Stage 1 writes | Capacity | p99 at 3,449 req/s | Worst batch | Seconds with a 25–50 ms batch |
|---|---|---|---|---|
| OS disk, host cache `ReadWrite` | 3,449–3,966 (one VM pair: below 3,000) | 12.7 ms (88 ms at 3,000 on that pair) | 171 ms | nearly all |
| data disk, no host cache | **4,560** | 15.9 ms | 118 ms | none |

Data disk writes averaged 1.65 ms (worst second 34 ms). 15 batches still took over 50 ms:

- One slow batch ~4 s after each step started (50–80 ms): a benchmark start-up effect,
  not steady-state behaviour.
- From 3,966 req/s, a 115–118 ms stall every ~10 s. Twice the Postgres sampler caught
  `IO:WalInitSync` at exactly those moments: Postgres creating and zero-filling a new 16 MB
  WAL segment, which commits wait for. On a fresh database every segment is new; a
  long-running one recycles old segments, so this is largely a benchmark artifact. Not yet
  fixed (`wal_init_zero = off` is the candidate).

**Reusing WAL segments** (cloud, 2026-12-09; `results/*-s01-walwarm-*`). With
`min_wal_size=2GB`, Postgres keeps WAL segments for reuse instead of deleting them. Before
the run, ~1 GB of WAL was written and dropped (a throwaway table, then `CHECKPOINT`), leaving
58 segments ready, as on a database that has been running a while.

| Writes (req/s) | 3,000 | 3,966 | 4,560 | 5,244 | 6,030 | 6,934 | 7,974 |
|---|---|---|---|---|---|---|---|
| p99 (ms) | 17.3 | 17.6 | 18.4 | 18.5 | 18.0 | 18.1 | 121.9 ✗ |

- No `IO:WalInitSync` waits at all, and p99 stays flat at about 18 ms up to 6,934 req/s:
  **stage 1 writes reach 6,934 req/s, 3.6× stage 0.**
- At 6,934 req/s nothing is near a limit: Postgres CPU 16%, app 16%, load generator 20%,
  disk 29% busy.
- The 9 batches over 50 ms all came 3–9 s after a step started, and grew with the rate
  (53 ms at 3,000 req/s, 150 ms at 7,974). Two of them failed the 7,974 step. A later
  180 s run showed they recur every ~30.7 s regardless of steps (see stage 2).

**Stage 2, read cache** (cloud, 2026-12-09; `results/*-s02-*`). The app keeps the encoded
JSON of `GET /products/{id}` in memory (moka, up to 100,000 products). A successful order
removes its product, so the app's own orders show immediately; entries expire after 10 s,
which bounds staleness from changes made elsewhere. Orders always check stock in the
database. Expiry was chosen from local hit rates at 5,000 reads/s: 1 s 44%, 10 s 65%,
60 s ~83%.

| Reads, same VMs | Capacity | p50 / p99 at 34,692 req/s | Postgres CPU at 34,692 req/s | Cache hits |
|---|---|---|---|---|
| cache off (stage 1) | 34,692 | 1.4 / 12.7 ms | 89% (152% at the failing step) | – |
| cache on | **69,773** | ~0.7 ms (0.7 / 29.5 at 69,773) | 27% | 92–93% |

- The cache doubled read capacity and took most of the load off Postgres (20–27% CPU at
  every rate). Cloud hit rates beat local ones because popular products are re-read
  within 10 s far more often at these rates.
- At 70–80k req/s the load generator's core was 85–88% busy, so the limit here is partly
  the test layout (load generator and app share app-1).
- A handful of cached reads took just over 1 s (max 1,015–1,072 ms), too few to affect
  p99. A delay of almost exactly 1 s suggests a dropped TCP connection attempt retried
  after the kernel's 1 s timeout. Stage 4 later found the app's queue for new connections
  held only 128, a likely cause.
- App CPU readings this run were noisy (some over 100% for a 1-CPU app) with 5 s sampling;
  capacity and Postgres figures are unaffected.

**The 30-second commit stall.** A write run held at 6,000 req/s for 180 s passed (p99
19.5 ms), but its batches over 50 ms recurred every ~30.7 s through the whole step
(17:21:38, 17:22:08, 17:22:39, 17:23:10, ...; commits of 90–130 ms). So the stalls earlier
blamed on step starts were never about step starts: the 30 s steps lined up with this
period. The period matches Linux's background writeback of dirty file data (written out
once ~30 s old), which would put a burst of table writes on the data disk alongside the
WAL.

Tested on 2026-12-09 (`results/*-s02-wb-*`): two 180 s holds at 6,000 writes/s on the same
VMs, first with the kernel's defaults (`vm.dirty_expire_centisecs=3000`,
`vm.dirty_writeback_centisecs=500`), then writing dirty data after 5 s, checked every 1 s
(`500` / `100`):

| Write hold, 6,000 req/s | Default writeback (30 s) | 5 s writeback |
|---|---|---|
| batches over 50 ms | 7, every ~30.7 s (52–137 ms) | 0 |
| p99 / p99.9 | 15.3 / 80.7 ms | 12.8 / 21.9 ms |
| slowest request | 105 ms | 57 ms |
| seconds with a >15 MB/s disk burst | 4 | 0 |

Confirmed: the stalls were the kernel writing out ~30 s of accumulated table data in one
burst. Database VMs now get the 5 s settings from cloud-init
(`/etc/sysctl.d/60-db-writeback.conf`).

**Write capacity with the fix** (cloud, 2026-12-09; `results/*-s02-write-cap-*`, stage 2
deploy): **11,562 req/s**, against 6,934 before it and 1,917 in stage 0. p99 stays at
14–15 ms up to 8,743 req/s; at 11,562 Postgres CPU is ~17%, the app ~29%, the load
generator ~29%, and the data disk 26% busy. The 13,296 step fails on ~107 ms commits every
~3 s with `IO:WalInitSync` back in the waits: at ~5 MB/s of WAL the ~1 GB pre-generated for
reuse runs out and Postgres creates new segments again. That's the fresh database, not the
design; a larger warm-up (or a database that has been running a while) would go further.

**Stage 3, asynchronous orders** (cloud, 2026-12-09; `results/*-s03-*`). With
`ASYNC_ORDERS=1`, `POST /orders` inserts the request into `order_requests` (batched: one
statement, one WAL flush) and answers `202` with a request id once that commit is durable.
A processor claims pending requests (`FOR UPDATE SKIP LOCKED`), places them with the stage 1
batch logic and marks each placed or failed in the same transaction; `GET
/orders/{request_id}` reports the outcome. Same VMs, fresh database per run:

| Writes | Stage 2, synchronous (`201` = placed) | Stage 3, asynchronous (`202` = queued) |
|---|---|---|
| capacity | **11,562** | 6,612 |
| reply time at ~6,600 req/s, p50 / p99 | 13.6 / 22.0 ms | **6.2 / 13.2 ms** |
| time until the order is placed | the reply | reply + queue lag (lag p50 13.2, p99 32.2 ms) |
| Postgres CPU at ~6,600 req/s | 7% | 14% |
| 30 s burst at 20,000 req/s, p50 / p95 / p99 | 15.6 / 69.1 / 103.9 ms | **8.5 / 34.0** / 157.8 ms |
| queue drained after the burst | – | 0.02 s after the last request |

- Asynchronous replies are about twice as fast at moderate load, but capacity is ~40%
  lower and an order takes longer to be placed (~6 ms to accept + ~13 ms queued, against
  ~14 ms synchronously). Every order is written twice: into the queue (its own commit and
  flush) and again when processed (plus an update of the queue row), so Postgres does about
  twice the work per order, and accepting competes with processing for the same flushes.
- The burst never built a backlog: the processor kept up at 20,000 orders/s and the queue
  was empty 0.02 s after the last request. The limit was accepting, i.e. writing into a
  queue that lives on the same database and disk it was meant to shield.
- So here async buys faster acknowledgements and nothing else. It pays off when the slow
  work comes after the queue (payments, email, other services) or when the queue lives on
  separate, cheaper storage (a log such as Kafka, or another machine); this app has neither.
- Correctness, checked locally: 20 concurrent orders against stock 3 give 20 accepted,
  3 placed, 17 failed; with the app killed mid-load (104 requests pending), all 50,343
  requests were placed exactly once after restart and stock totals matched. 49 of them were
  committed but their `202` never reached the client: a retrying client would order twice,
  the case idempotency keys exist for (not implemented).

**Stage 4, two app servers** (cloud, 2026-12-10; `results/*-s05-mono*`). `LAYOUT=two-apps`:
`app-1` and `app-2` (`Standard_F1als_v7`, one whole core each) and `db-1`
(`Standard_D2als_v7`) in eastus behind a private Azure load balancer, load from a 4-vCPU VM
in eastus2, ~5 ms away. Steps grow 1.25× (reads) and 1.2× (writes), so a capacity is only
known to within one step.

| | One app server (4 runs) | Two app servers (1 run) |
|---|---|---|
| read capacity | 38,145 in three, 47,681 in one | **116,407** |
| most reads served per second, overloaded | 47,106–50,697 | 121,312 |
| read p99 at 38,145 req/s | 6.8–7.6 ms | 6.5 ms |
| app server CPU at the limit (whole VM) | 100% | 99% and 94% |
| write capacity | not re-measured | 11,942 |

- **Reads scale about linearly.** More than double, because the two VMs aren't equal:
  `app-2` served up to ~68,000 reads/s and `app-1`, the one in the single-server runs,
  ~52,000.
- **The limit is the app servers' CPU**, and about 70% of it is the kernel's network
  handling, not the app's own code. The database was at 18%.
- **Writes don't scale with app servers.** They fail on ~112 ms commits every 2–3 s, which
  look like the fresh database creating WAL segments again (stage 2). Those stalls now
  spread: while one server's batch waits to commit, the other's waits ~115 ms for the same
  popular products' rows.
- **The app's connection queue was too short.** In the very first attempt
  (`results/*-s04-apps1-read`, 3,000 connections opened at once) the kernel dropped 1,237
  connection attempts because the app's listen backlog was 128. It is now 4,096.
- **New trade-off:** an order clears its product only from the cache of the server that took
  it. The other keeps showing the old stock until its copy expires, up to 10 s. Orders
  still check the database: locally, 40 orders over both servers against stock 3 gave
  exactly 3 successes.
- These reads can't be compared with stage 2's 69,773: there the load generator ran on the
  app's own VM, so requests never crossed a network.

**How the benchmark hid half of that.** A first session the same day
(`results/*-s04b-*`, `*-s04c-*`) gave 31,250 reads/s with one server and 61,033 with two,
with cores only 71–80% busy and no cause found. Recording each request's start time ruled
out the suspected cause (slow requests clustering at the start of a step) and found two
real ones, both in the benchmark:

| One server | p99 |
|---|---|
| 39,062 reads/s, 2,000 connections | 59 and 110 ms |
| 39,062 reads/s, 500 connections | 6.7 and 6.8 ms |
| 30,516 reads/s, 500 connections, `docker stats` over SSH every 5 s | 56.7 ms |
| 30,516 reads/s, 500 connections, no sampling | 6.5 ms |

`STATS=ssh` now reads whole-machine CPU over one lasting connection instead. Stages 0–3
used the old sampler on a VM the load generator shared, so their read figures may be low
for the same reason.

**Stage 5, microservices** (cloud, 2026-12-10; `results/*-s05-*`, one run each). Same VMs as
stage 4. The app is split into a catalog service (products, stock, the read cache) and an
orders service, each with its own database, plus a gateway as the single entry point. To
give the split a fair chance, both VMs run every service (same CPU, same number of database
connections), all versions share the same stock and order code, and the orders service
reserves stock for a whole batch in one call.

| Two app servers | Monolith | Services + gateway | Services, no gateway |
|---|---|---|---|
| read capacity | **116,407** | 38,145 | 93,126 |
| most reads served per second | 121,312 | 40,268 | 115,195 |
| write capacity | **11,942** | 9,952 | 9,952 |
| write p50 / p99 at 9,952 req/s | 21.3 / 30.4 ms | 23.3 / 34.2 ms | 21.5 / 30.8 ms |
| app servers' CPU at 9,952 writes/s | 12–15% | 35–37% | 15–16% |
| database CPU at 9,952 writes/s | 26% | 37% | 38% |

- **The gateway is what costs reads.** Every read becomes two requests, received, sent on,
  answered and passed back, on cores that already spend most of their time on networking.
  Without it, reads run the same code as the monolith and served within 5% as many.
- **Writes cost more CPU than time.** A batch needs a network call and a second commit
  (~7 ms), but at moderate load that barely shows in latency, probably because the stock
  rows are locked for less time, so batches wait less on each other. All three versions fail on the same
  WAL stalls, so the one-step difference in capacity could be noise.
- **Crashes lose track of stock.** Killing the order-taking process 5 times under load,
  locally: the monolith's stock and orders still matched exactly; the services had 63 units
  of stock reserved for orders that don't exist, because a crash can land between the two
  databases. Fixing that needs a saga or outbox, which would add more writes.
- What this doesn't measure is what services are for: teams deploying independently,
  scaling or isolating parts separately. Here both services were scaled together, and the
  services are small; with heavier work per request the hop would matter less.

**Stage 6, chat** (cloud, 2026-12-10; `results/*-s06-*`). `LAYOUT=one-app`: the chat server on
a `Standard_F1als_v7` (1 core, 2 GB), Postgres on the same size as before, and the load
generator in eastus2, ~5 ms away. A message is committed before anyone receives it; its
delivery time runs from the moment it was due to be sent until each member of the room has
it. Same 50 ms p99 limit, and a step also fails if any delivery is missing.

Connections, with 700 messages/s in rooms of 6 going on throughout:

| Open connections | 9,996 | 24,996 | 49,998 | 75,000 | 99,996 | 125,000 |
|---|---|---|---|---|---|---|
| p99 | 13.6 ms | 13.7 ms | 13.7 ms | 13.7 ms | 13.7 ms | out of memory |
| server CPU | 7% | 8% | 10% | 11% | 12% | – |
| memory used (of 1,893 MB) | 638 MB | 839 MB | 1,136 MB | 1,405 MB | 1,683 MB | – |

Messages, with 50,000 connections open:

| | Rooms of 6 (2 runs) | Rooms of 100 (1 run) |
|---|---|---|
| capacity | **6,000 messages/s**, both runs | 600 messages/s |
| deliveries at capacity | 36,000/s | **60,000/s** |
| p50 / p99 at capacity | 12.8 / 25 ms | 15.2 / 19.8 ms |
| server CPU at capacity | 57% | 84% |
| next step | 8,000: p99 52 and 56 ms at 74% CPU | 800: CPU full, 78,584/s delivered |

- **Nothing was lost** in any step, including the failing ones.
- **A connection costs ~11 KB**, kernel included. With the WebSocket library's default read
  buffer (128 KB) the same server ran out of memory between 5,000 and 10,000 connections.
- **Deliveries are the work, not messages.** One message to a room of 100 costs the server
  about as much as 17 to rooms of 6.
- **Why rooms of 6 fail at 8,000 messages/s isn't known**: the CPU had room. It misses the
  limit narrowly, and the occasional 80–190 ms delays look like earlier stages' commit
  stalls, which weren't recorded here.
- Checked locally: outsiders can't post to a room, a reader that stops reading is closed,
  and after a `kill -9` under load every delivered message was in the database.
- **Not covered:** encryption (TLS adds memory and CPU per connection), logins, loading
  history under load, typing and presence signals, phones that come and go, and a second
  server. One process means a restart disconnects everyone.
- The load tool started each message's clock one message gap too early, so the delivery
  times above are up to 1 / rate too high: 1.4 ms at 700 messages/s, 0.2 ms at 6,000, 1.7
  ms at 600. Fixed since; it doesn't change any pass or fail.

**SQLite at equal durability** (`SQLITE_SYNC=FULL`, cloud, 2026-12-09): it failed its first
step. At 200 req/s offered it achieved 85 req/s with p99 21.7 s, against 1,917 req/s with the
default `NORMAL`. Each commit waits for the disk, and with 8 connections the waiting writers
also sleep in SQLite's busy handler. Where exactly between 0 and 200 req/s it would pass
wasn't measured. With per-commit durability, SQLite here is about 20× behind Postgres.

**Tried and reverted, SQLite single writer** (2026-12-09, local A/B on the laptop, old and new
alternating, two runs each): orders went through a separate 1-connection write pool (queueing
in the app instead of retrying on `SQLITE_BUSY`), with checkpoints moved to a background task.
Write capacity was 1,370 / 1,370 req/s against 1,917 / 1,370 for the 8-connection original,
with higher p99 at every rate and much lower CPU. Serialising whole requests (about 0.6 ms
each here) cost more than the busy-retry sleeps it removed. The patch isn't kept.
`SQLITE_SYNC=FULL` (each commit waits for the disk, like Postgres) is kept for comparing the
two databases at equal durability.

Local preview of stage 0 (laptop, i5-4300U: app on 2 hyperthreads, Postgres on 1, oha on
the sibling hyperthread, so not comparable with cloud numbers):

| Stage 0, local | Reads (req/s) | Writes (req/s) | What gave out |
|---|---|---|---|
| SQLite | 7,522 | 1,502 | app CPU on reads (91%); writes queue behind SQLite's single writer |
| Postgres | 2,742 → 5,373 on rerun | 1,073 | unclear: neither app nor Postgres CPU saturated, and Postgres shares a physical core with oha |

## Running locally

Every stage has a compose file with the same CPU pinning (app on CPUs 0–1, Postgres on 2,
CPU 3 left for the load generator; stage 4 runs two app servers, on ports 18081 and 18082, and stage 6 is tested with
`chat-load` instead of `bench/step.sh`, see its compose file):

```bash
cd stages/02-read-cache && docker compose up --build -d && cd -   # or 00-single-node (--profile postgres|sqlite), 01-batched-writes, 03-async-orders
LOADGEN_CPU=3 bench/step.sh s02 read
LOADGEN_CPU=3 bench/step.sh s02 write
```

Local numbers on a laptop are useful for checking that something works, not for how fast it
is: repeated runs here varied by 2× or more.

Requires Docker, [oha](https://github.com/hatoo/oha), `jq`, `curl` and Python 3. Cloud runs also need
[mise](https://mise.jdx.dev) (pins Terraform via `mise.toml`) and the Azure CLI.
