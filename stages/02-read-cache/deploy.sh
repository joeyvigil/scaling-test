# Stage 2 on cloud VMs: stage 1 (batched writes, Postgres on the uncached data disk, WAL
# warm-up) plus an in-memory read cache in the app (READ_CACHE=1). Sourced by
# `bench/cloud.sh deploy 02-read-cache postgres`.
# Env: CACHE_SIZE (products, default 100000), CACHE_TTL_MS (default 10000: at 5,000 reads/s
# locally, 1 s gave a 44% hit rate, 10 s 65%, 60 s ~83%), READ_CACHE=0 (stage 1 behaviour,
# for comparisons on the same VMs), and everything
# stage 1's deploy takes (POOL_SIZE, BATCH_*, DIAG, WAL_WARM).
# min_wal_size=2GB keeps the WAL segments written while seeding for reuse, so the benchmark
# doesn't stall on creating and zero-filling new 16 MB segments (IO:WalInitSync), as a
# freshly created database otherwise does every ~10 s at 4,000+ orders/s. A long-running
# database recycles its segments anyway; 2 GB is a common setting for write-heavy ones.
# Once the app has seeded the database, ~1 GB of WAL is written and dropped (a throwaway
# table, then CHECKPOINT), so ~58 segments are ready for reuse, as on a database that has
# run for a while. Without it the first ~300 MB of benchmark writes still create segments.
# WAL_WARM=0 skips it.
profile=$1
[[ $profile == postgres ]] || { echo "stage 2 is Postgres only (profile: postgres)" >&2; return 1; }
app=$(names app | head -1)
db=$(names db | head -1)

on "$app" 'docker rm -f app >/dev/null 2>&1; docker volume rm -f sqlite-data >/dev/null 2>&1; true'
log "starting Postgres on $db"
on "$db" 'docker rm -f postgres >/dev/null 2>&1; docker volume rm -f pg-data >/dev/null 2>&1
      if mountpoint -q /data; then sudo rm -rf /data/pg; vol=/data/pg; else vol=pg-data; fi
  docker run -d --name postgres --restart unless-stopped --network host \
    -e POSTGRES_USER=app -e POSTGRES_PASSWORD=app -e POSTGRES_DB=catalog \
    -v $vol:/var/lib/postgresql postgres:19 \
    -c shared_buffers=1GB -c effective_cache_size=3GB -c max_connections=200 \
    -c min_wal_size=2GB -c max_wal_size=4GB' >/dev/null
on "$app" "docker run -d --name app --restart unless-stopped --network host $APP_CPUSET \
  -e DATABASE_URL=postgres://app:app@$(priv "$db"):5432/catalog -e POOL_SIZE=${POOL_SIZE:-64} \
  -e ORDER_BATCH=1 -e BATCH_MAX=${BATCH_MAX:-512} -e BATCH_WORKERS=${BATCH_WORKERS:-1} \
  -e DIAG=${DIAG:-0} \
  -e READ_CACHE=${READ_CACHE:-1} -e CACHE_SIZE=${CACHE_SIZE:-100000} -e CACHE_TTL_MS=${CACHE_TTL_MS:-10000} \
  scaling-catalog" >/dev/null

if [[ ${WAL_WARM:-1} != 0 ]]; then
  log "waiting for the app to seed the database"
  on "$app" 'for i in $(seq 900); do curl -sf localhost:8080/health >/dev/null && exit 0; sleep 1; done; exit 1' ||
    { echo "app never became healthy" >&2; return 1; }
  log "pre-generating ~1 GB of WAL for reuse"
  on "$db" "docker exec postgres psql -U app -d catalog -Atq \
    -c \"CREATE TABLE wal_warm AS SELECT repeat('x', 900) AS pad FROM generate_series(1, 1000000)\" \
    -c 'DROP TABLE wal_warm' -c 'CHECKPOINT' \
    -c \"SELECT count(*) || ' WAL segments ready (' || pg_size_pretty(sum(size)) || ')' FROM pg_ls_waldir()\""
fi

TARGET="http://$(priv "$app"):8080"
