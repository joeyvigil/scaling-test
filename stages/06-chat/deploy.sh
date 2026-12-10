# Stage 6 on cloud VMs: the chat server (chat/) on app-1, Postgres on db-1 set up as in the
# later store stages (uncached data disk, WAL warm-up). Needs a layout with a load generator:
#   LAYOUT=one-app bench/cloud.sh up
#   bench/cloud.sh deploy 06-chat postgres
#   bench/cloud.sh chat s06 --conns 10000,50000 --rates 1000,2000,4000
# Env: WS_BUFFER (read buffer per connection, default 4096 bytes; the WebSocket library's own
# default is 131072), WAL_WARM=0.
profile=$1
[[ $profile == postgres ]] || { echo "stage 6 is Postgres only (profile: postgres)" >&2; return 1; }
colocated && { echo "stage 6 needs a load generator VM: LAYOUT=one-app bench/cloud.sh up" >&2; return 1; }
app=$(names app | head -1)
db=$(names db | head -1)

on "$app" 'docker rm -f chat app gateway catalog orders >/dev/null 2>&1; true'
# Docker loads the kernel's connection tracking, whose table is too small for this many
# connections; beyond it the kernel silently drops new ones.
for vm in "$app" "$(loadgen)"; do
  on "$vm" 'sudo -n sysctl -q -w net.ipv4.tcp_max_syn_backlog=4096; sudo -n sysctl -q -w net.netfilter.nf_conntrack_max=524288 || true'
done
log "starting Postgres on $db"
on "$db" 'docker rm -f postgres >/dev/null 2>&1; docker volume rm -f pg-data >/dev/null 2>&1
      if mountpoint -q /data; then sudo rm -rf /data/pg; vol=/data/pg; else vol=pg-data; fi
  docker run -d --name postgres --restart unless-stopped --network host \
    -e POSTGRES_USER=app -e POSTGRES_PASSWORD=app -e POSTGRES_DB=chat \
    -v $vol:/var/lib/postgresql postgres:19 \
    -c shared_buffers=1GB -c effective_cache_size=3GB -c max_connections=200 \
    -c min_wal_size=2GB -c max_wal_size=4GB' >/dev/null
on "$db" 'until docker exec postgres pg_isready -q -h 127.0.0.1 -U app -d chat; do sleep 1; done'
# One client address can open ~64,000 connections per server port, hence several ports. If
# memory runs out, the kernel should end the chat server rather than anything else.
on "$app" "docker run -d --name chat --network host --ulimit nofile=1000000:1000000 --oom-score-adj 1000 \
  -e DATABASE_URL=postgres://app:app@$(priv "$db"):5432/chat -e PORTS=8080,8081,8082,8083 \
  -e WS_BUFFER=${WS_BUFFER:-4096} scaling-chat" >/dev/null

if [[ ${WAL_WARM:-1} != 0 ]]; then
  log "pre-generating ~1 GB of WAL for reuse"
  on "$db" "docker exec postgres psql -U app -d chat -Atq \
    -c \"CREATE TABLE wal_warm AS SELECT repeat('x', 900) AS pad FROM generate_series(1, 1000000)\" \
    -c 'DROP TABLE wal_warm' -c 'CHECKPOINT' \
    -c \"SELECT count(*) || ' WAL segments ready (' || pg_size_pretty(sum(size)) || ')' FROM pg_ls_waldir()\""
fi

ip=$(priv "$app")
TARGET="http://$ip:8080,http://$ip:8081,http://$ip:8082,http://$ip:8083"
