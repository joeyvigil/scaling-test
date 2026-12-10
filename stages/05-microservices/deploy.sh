# Stage 5 on cloud VMs: stage 4 with the app split into services. Each app VM runs a gateway,
# a catalog and an orders service, so the split gets the same CPU as stage 4's two servers,
# and the same number of database connections (32 + 32 per VM instead of 64). Products and
# orders live in separate databases on the same Postgres server. Services call each other's
# instances on both VMs in turn. Needs the two-apps layout:
#   LAYOUT=two-apps bench/cloud.sh up
#   bench/cloud.sh deploy 05-microservices postgres
# Env: EDGE, the service behind the load balancer: `gateway` (default), or `catalog` /
# `orders` to leave the gateway out and send reads / writes straight to their service; and
# BATCH_MAX, DIAG, READ_CACHE, CACHE_SIZE, CACHE_TTL_MS, WAL_WARM as in stage 4.
profile=$1
[[ $profile == postgres ]] || { echo "stage 5 is Postgres only (profile: postgres)" >&2; return 1; }
edge=${EDGE:-gateway}
[[ $edge =~ ^(gateway|catalog|orders)$ ]] || { echo "EDGE must be gateway, catalog or orders" >&2; return 1; }
mapfile -t apps < <(names app)
db=$(names db | head -1)
lb=$(lb_ip)
[[ -n $lb ]] || { echo "no load balancer: create the VMs with LAYOUT=two-apps bench/cloud.sh up" >&2; return 1; }

# The load balancer sends traffic to port 8080.
declare -A port=([gateway]=8083 [catalog]=8081 [orders]=8082)
port[$edge]=8080
urls() { local a out=""; for a in "${apps[@]}"; do out+="http://$(priv "$a"):${port[$1]},"; done; echo "${out%,}"; }
catalog_urls=$(urls catalog) orders_urls=$(urls orders) pg="postgres://app:app@$(priv "$db"):5432"

for app in "${apps[@]}"; do on "$app" 'docker rm -f app gateway catalog orders >/dev/null 2>&1; true'; done
log "starting Postgres on $db"
on "$db" 'docker rm -f postgres >/dev/null 2>&1; docker volume rm -f pg-data >/dev/null 2>&1
      if mountpoint -q /data; then sudo rm -rf /data/pg; vol=/data/pg; else vol=pg-data; fi
  docker run -d --name postgres --restart unless-stopped --network host \
    -e POSTGRES_USER=app -e POSTGRES_PASSWORD=app -e POSTGRES_DB=catalog \
    -v $vol:/var/lib/postgresql postgres:19 \
    -c shared_buffers=1GB -c effective_cache_size=3GB -c max_connections=200 \
    -c min_wal_size=2GB -c max_wal_size=4GB' >/dev/null
on "$db" 'until docker exec postgres pg_isready -q -h 127.0.0.1 -U app -d catalog; do sleep 1; done
  docker exec postgres createdb -U app orders'

start() { # VM SERVICE [docker run args...]
  local vm=$1 svc=$2; shift 2
  on "$vm" "docker run -d --name $svc --restart unless-stopped --network host --ulimit nofile=65536:65536 \
    -e SERVICE=$svc -e PORT=${port[$svc]} -e DIAG=${DIAG:-0} $* scaling-catalog" >/dev/null
}
for app in "${apps[@]}"; do
  log "starting the services on $app"
  on "$app" 'sudo -n sysctl -q -w net.ipv4.tcp_max_syn_backlog=4096'
  start "$app" catalog -e DATABASE_URL="$pg/catalog" -e POOL_SIZE=32 \
    -e READ_CACHE="${READ_CACHE:-1}" -e CACHE_SIZE="${CACHE_SIZE:-100000}" -e CACHE_TTL_MS="${CACHE_TTL_MS:-10000}"
  start "$app" orders -e DATABASE_URL="$pg/orders" -e POOL_SIZE=32 \
    -e BATCH_MAX="${BATCH_MAX:-512}" -e CATALOG_URLS="$catalog_urls"
  [[ $edge != gateway ]] || start "$app" gateway -e CATALOG_URLS="$catalog_urls" -e ORDERS_URLS="$orders_urls"
done
for app in "${apps[@]}"; do
  for svc in catalog orders gateway; do
    [[ $svc != gateway || $edge == gateway ]] || continue
    on "$app" "for i in \$(seq 900); do curl -sf localhost:${port[$svc]}/health >/dev/null && exit 0; sleep 1; done; exit 1" ||
      { echo "$svc on $app never became healthy" >&2; return 1; }
  done
done

if [[ ${WAL_WARM:-1} != 0 ]]; then
  log "pre-generating ~1 GB of WAL for reuse"
  on "$db" "docker exec postgres psql -U app -d catalog -Atq \
    -c \"CREATE TABLE wal_warm AS SELECT repeat('x', 900) AS pad FROM generate_series(1, 1000000)\" \
    -c 'DROP TABLE wal_warm' -c 'CHECKPOINT' \
    -c \"SELECT count(*) || ' WAL segments ready (' || pg_size_pretty(sum(size)) || ')' FROM pg_ls_waldir()\""
fi

# The load balancer probes /health every 5 s; give it time to add servers.
sleep 15
log "services on ${apps[*]}; the load balancer sends to: $edge"
TARGET="http://$lb:8080"
