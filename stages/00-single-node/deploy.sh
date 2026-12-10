# Stage 0 on cloud VMs. Sourced by `bench/cloud.sh deploy 00-single-node PROFILE`,
# which provides on/priv/names/APP_CPUSET and expects TARGET to be set.
# POOL_SIZE overrides the app's database connection pool (default 8 SQLite, 64 Postgres:
# 16 limited reads to ~10k req/s, see docs/findings.md). SQLITE_SYNC=NORMAL|FULL picks SQLite's
# commit durability (default NORMAL; FULL waits for the disk on every commit, like Postgres).
#   sqlite:   app-1 runs the app with a local SQLite file (db-1 sits idle)
#   postgres: app-1 runs the app, db-1 runs Postgres
profile=$1
app=$(names app | head -1)
db=$(names db | head -1)

# Start from a clean slate on every VM this stage uses.
on "$app" 'docker rm -f app >/dev/null 2>&1; docker volume rm -f sqlite-data >/dev/null 2>&1; true'

case $profile in
  sqlite)
    on "$app" "docker run -d --name app --restart unless-stopped --network host $APP_CPUSET \
      -e DATABASE_URL=sqlite:/data/catalog.db -e POOL_SIZE=${POOL_SIZE:-8} -e SQLITE_SYNC=${SQLITE_SYNC:-NORMAL} \
      -v sqlite-data:/data scaling-catalog" >/dev/null
    ;;
  postgres)
    log "starting Postgres on $db"
    on "$db" 'docker rm -f postgres >/dev/null 2>&1; docker volume rm -f pg-data >/dev/null 2>&1
      if mountpoint -q /data; then sudo rm -rf /data/pg; vol=/data/pg; else vol=pg-data; fi
      docker run -d --name postgres --restart unless-stopped --network host \
        -e POSTGRES_USER=app -e POSTGRES_PASSWORD=app -e POSTGRES_DB=catalog \
        -v $vol:/var/lib/postgresql postgres:19 \
        -c shared_buffers=1GB -c effective_cache_size=3GB -c max_connections=200' >/dev/null
    on "$app" "docker run -d --name app --restart unless-stopped --network host $APP_CPUSET \
      -e DATABASE_URL=postgres://app:app@$(priv "$db"):5432/catalog -e POOL_SIZE=${POOL_SIZE:-64} \
      scaling-catalog" >/dev/null
    ;;
  *) echo "unknown profile: $profile (sqlite|postgres)" >&2; return 1 ;;
esac

TARGET="http://$(priv "$app"):8080"
