# How far does a small server go?

Take one small app server and one database. Send traffic until something breaks, fix that,
and repeat. This repo is seven rounds of it, on Azure machines with one or two CPUs, with
every result measured.

**The short answer: much further than system design courses tend to suggest. The limits were
mostly settings, not architecture.**

| On small machines | Start | Best |
|---|---|---|
| Orders saved per second (one app server) | 1,917 | **11,562** |
| Product reads per second (one app server) | 28,274 | **69,773** |
| Product reads per second (two app servers) | – | **116,407** |
| Open chat connections (one core, 2 GB) | – | **100,000** |

A rate counts only if 99% of requests finish within 50 ms and fewer than 1% fail. Every
order and message is on disk before it's confirmed.

> This is a performance experiment, not production code. It has no logins, no encryption
> between its parts, and a hardcoded test password.

## Making one server fast

The first app is a small store: look up a product, place an order. It's written in Rust,
with Postgres as the database.

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/writes-dark.svg">
  <img src="docs/img/writes-light.svg" width="640" alt="Bar chart. Orders per second after each fix: 1,917 at the start, 3,756 with batching, 4,560 with an uncached disk, 6,934 reusing log files, 11,562 with smoother disk writes.">
</picture></p>

Only the first fix changed the app: instead of one disk write per order, orders that arrive
together are saved together. The other three are settings of the disk, the database and
Linux. At the end, the database was using about 17% of its CPU.

Reads had a simpler answer. A few products get most of the traffic, so keeping those in
memory for 10 seconds answered 93% of reads without touching the database, and doubled
what the server could handle.

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/arch-store-dark.svg">
  <img src="docs/img/arch-store-light.svg" width="720" alt="Diagram. Clients send reads and orders to one app server. A read cache answers most reads; an order batcher saves orders together. Postgres keeps its data on its own disk.">
</picture></p>

<p align="center"><sub>In every diagram, blue marks what that round added.</sub></p>

### The stall that came back every 31 seconds

For a while, orders froze for about 100 ms at regular intervals. The benchmark, the load
generator and the app were each suspected and cleared. The cause was Linux, which collected
30 seconds of file changes and then wrote them all at once, in front of the orders.

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/stalls-dark.svg">
  <img src="docs/img/stalls-light.svg" width="640" alt="Two line charts of the slowest order in each second. Before the change it spikes to about 100 ms every 31 seconds; after it stays under 28 ms.">
</picture></p>

## Adding a second server

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/arch-two-servers-dark.svg">
  <img src="docs/img/arch-two-servers-light.svg" width="720" alt="Diagram. Clients reach a load balancer that spreads connections over two app servers, each running the whole app with its own cache. Both use one Postgres database.">
</picture></p>

Two app servers behind a load balancer roughly doubled reads. Orders didn't improve, because
both servers still save to the same database. There's one new trade-off: each server has its
own cache, so one can show a stock count up to 10 seconds old after the other takes an order.

## Splitting it into microservices

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/arch-services-dark.svg">
  <img src="docs/img/arch-services-light.svg" width="720" alt="Diagram. A gateway forwards reads to a catalog service and orders to an orders service, each with its own database. The orders service reserves stock in the catalog, then saves the order.">
</picture></p>

The same two servers, the same code for stock and orders, but split the way system design
courses usually draw it.

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/services-dark.svg">
  <img src="docs/img/services-light.svg" width="640" alt="Bar chart. Reads per second: whole app on two servers 116,407; services without a gateway 93,126; services behind a gateway 38,145; whole app on one server 47,681.">
</picture></p>

- **The gateway cost two thirds of the reads.** At full load, about 70% of a server's CPU
  goes to moving network traffic, and a gateway makes every request cross the network twice.
- **Orders were slightly slower**: 9,952 a second against 11,942. That's one step of the
  test, measured once, so it could be noise.
- **Crashes lost track of stock.** After five crashes under load, the single app's numbers
  still matched exactly. The split version had 63 items reserved for orders that don't
  exist, because a crash can land between its two databases.

This doesn't test what microservices are mainly for: letting many teams build and release
independently. It shows what that costs when you don't need it.

## A different app: chat

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/arch-chat-dark.svg">
  <img src="docs/img/arch-chat-light.svg" width="720" alt="Diagram. A message goes from the sender to the chat server, is saved to Postgres with others, and is then delivered to everyone connected to the room.">
</picture></p>

One server with a single core and 2 GB of memory held 100,000 open connections at 12% CPU.
With 50,000 connected, it carried 6,000 messages a second in rooms of 6, and none were lost.

<p align="center"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/chat-memory-dark.svg">
  <img src="docs/img/chat-memory-light.svg" width="640" alt="Line chart of server memory against open connections. With a 4 KB buffer it reaches 1,683 MB at 100,000 connections. With the default 128 KB buffer it is at 1,221 MB with 5,000 and crashes before 10,000.">
</picture></p>

One setting made that possible. The WebSocket library reserves 128 KB per connection by
default, which crashed the same server before 10,000.

## What this would carry

Rough estimates, based on assumptions about how often people use such apps:

- **A store with 10 million users**: around 3,500 reads a second at a big sale, and tens of
  orders. A few percent of what one server handled.
- **A chat app with 1 million users**: around 700 messages a second at the busiest moment,
  with 25,000–50,000 people connected. The chat server carried that at 10% CPU. Its disk
  would fill in about three weeks.

Real apps hit other limits first: heavier queries such as search and reports, more data than
fits in memory, and the fact that a single server is a single point of failure.

## What I learned

1. **Find the cause before fixing.** Several confident guesses were wrong, and only
   measurements showed it.
2. **Most limits were settings**: a connection pool, a disk cache, a Linux timer, a buffer
   size. Defaults are chosen for someone else's workload.
3. **Doing work in batches** was the biggest win for writing, and **caching** for reading.
4. **Textbook patterns need measuring.** Queueing orders to process later made replies
   faster but handled 40% fewer orders, because the queue used the same disk it was meant
   to protect.
5. **Test the benchmark too.** Too many open connections and its own CPU monitoring once
   hid half of what two servers could do.

## Every round

| | What was tried | Reads/s | Orders/s | Verdict |
|---|---|---|---|---|
| 0 | One app server, one database | 28,274 | 1,917 | starting point |
| 1 | Batching, then three disk and database fixes | 34,692 | 6,934 | keep |
| **2** | **Read cache, Linux disk setting** | **69,773** | **11,562** | **best on one server** |
| 3 | Queue orders, process them later | 69,773 | 6,612 | not worth it here |
| **4** | **Two app servers** | **116,407** | 11,942 | **best for reads** |
| 5 | Microservices on round 4's servers | 38,145 | 9,952 | worse here |
| 6 | Chat server | 100,000 connections | 6,000 messages/s | one core is plenty |

Rounds 4 to 6 used different machines, with the load coming from another region, so compare
them with each other and not with rounds 0 to 3.

Not answered: why chat in small rooms stopped at 6,000 messages a second with CPU to spare.
Not tried: reads and orders at the same time, a second database for reads, and a second chat
server.

## More

- **[Findings](docs/findings.md)**: how each number was measured, and every wrong turn.
- **[Running it yourself](docs/running.md)**: on your own machine, or on Azure's free trial.
- **Code**: the store is in [`app/`](app), chat in [`chat/`](chat), each round's setup in
  [`stages/`](stages), the benchmark in [`bench/`](bench) and the machines in
  [`infra/azure/`](infra/azure).
