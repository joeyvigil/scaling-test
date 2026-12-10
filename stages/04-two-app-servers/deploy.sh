# Stage 4 on cloud VMs: stage 2 (batched writes, uncached data disk, WAL warm-up, read cache)
# on several app servers behind Azure's load balancer. Needs the two-apps layout:
#   LAYOUT=two-apps bench/cloud.sh up
#   bench/cloud.sh deploy 04-two-app-servers postgres
# Each app server has its own cache. An order clears its product from the cache of the
# server that took it; the other server can show the old stock until its copy expires
# (CACHE_TTL_MS). Orders always check stock in the database, so nothing is oversold.
# Env: APPS (how many app VMs to run, default all; APPS=1 is the one-server baseline on the
# same VMs, still through the load balancer), and everything stage 2's deploy takes
# (POOL_SIZE is per app server).
profile=$1
[[ $profile == postgres ]] || { echo "stage 4 is Postgres only (profile: postgres)" >&2; return 1; }
mapfile -t all_apps < <(names app)
db=$(names db | head -1)
lb=$(lb_ip)
[[ -n $lb ]] || { echo "no load balancer: create the VMs with LAYOUT=two-apps bench/cloud.sh up" >&2; return 1; }
n_apps=${APPS:-${#all_apps[@]}}
(( n_apps >= 1 && n_apps <= ${#all_apps[@]} )) || { echo "APPS must be 1 to ${#all_apps[@]}" >&2; return 1; }
apps=("${all_apps[@]:0:n_apps}")

# Stop every app server first, including ones this run doesn't use.
for app in "${all_apps[@]}"; do on "$app" 'docker rm -f app gateway catalog orders >/dev/null 2>&1; true'; done
log "starting Postgres on $db"
on "$db" 'docker rm -f postgres >/dev/null 2>&1; docker volume rm -f pg-data >/dev/null 2>&1
      if mountpoint -q /data; then sudo rm -rf /data/pg; vol=/data/pg; else vol=pg-data; fi
  docker run -d --name postgres --restart unless-stopped --network host \
    -e POSTGRES_USER=app -e POSTGRES_PASSWORD=app -e POSTGRES_DB=catalog \
    -v $vol:/var/lib/postgresql postgres:19 \
    -c shared_buffers=1GB -c effective_cache_size=3GB -c max_connections=200 \
    -c min_wal_size=2GB -c max_wal_size=4GB' >/dev/null
for app in "${apps[@]}"; do
  log "starting the app on $app"
  # Half-open connections the kernel keeps; the default on a 2 GB VM is 128.
  on "$app" 'sudo -n sysctl -q -w net.ipv4.tcp_max_syn_backlog=4096'
  on "$app" "docker run -d --name app --restart unless-stopped --network host $APP_CPUSET \
    --ulimit nofile=65536:65536 \
    -e DATABASE_URL=postgres://app:app@$(priv "$db"):5432/catalog -e POOL_SIZE=${POOL_SIZE:-64} \
    -e ORDER_BATCH=1 -e BATCH_MAX=${BATCH_MAX:-512} -e BATCH_WORKERS=${BATCH_WORKERS:-1} \
    -e DIAG=${DIAG:-0} \
    -e READ_CACHE=${READ_CACHE:-1} -e CACHE_SIZE=${CACHE_SIZE:-100000} -e CACHE_TTL_MS=${CACHE_TTL_MS:-10000} \
    scaling-catalog" >/dev/null
done
# The first to connect seeds the database; the others wait for it (advisory lock).
for app in "${apps[@]}"; do
  on "$app" 'for i in $(seq 900); do curl -sf localhost:8080/health >/dev/null && exit 0; sleep 1; done; exit 1' ||
    { echo "$app never became healthy" >&2; return 1; }
done

if [[ ${WAL_WARM:-1} != 0 ]]; then
  log "pre-generating ~1 GB of WAL for reuse"
  on "$db" "docker exec postgres psql -U app -d catalog -Atq \
    -c \"CREATE TABLE wal_warm AS SELECT repeat('x', 900) AS pad FROM generate_series(1, 1000000)\" \
    -c 'DROP TABLE wal_warm' -c 'CHECKPOINT' \
    -c \"SELECT count(*) || ' WAL segments ready (' || pg_size_pretty(sum(size)) || ')' FROM pg_ls_waldir()\""
fi

# The load balancer probes /health every 5 s; give it time to add and drop servers.
sleep 15
log "${#apps[@]} app server(s) behind the load balancer: ${apps[*]}"
TARGET="http://$lb:8080"
