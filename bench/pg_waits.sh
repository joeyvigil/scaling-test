#!/usr/bin/env bash
# Sample what Postgres is waiting on, plus disk stats, until killed. Runs on the db VM
# (bench/cloud.sh starts it when PGWAITS=1).
#
# Usage: bench/pg_waits.sh OUT_PREFIX
#   OUT_PREFIX-waits.txt   "HH:MM:SS <wait_type>:<wait_event> <active backends>" every 0.5 s.
#                          CPU:running means executing, not waiting. Lock:transactionid and
#                          Lock:tuple are row-lock queues; IO:WALSync and LWLock:WALWrite
#                          are commits waiting for the disk.
#   OUT_PREFIX-iostat.txt  `iostat -dxm 1`: per-disk IOPS, throughput, latency, utilisation.
# The sampling itself costs a few percent of one core on the db VM.
set -uo pipefail
out=${1:?usage: bench/pg_waits.sh OUT_PREFIX}

iostat -dxm 1 > "$out-iostat.txt" &
iostat_pid=$!
trap 'kill $iostat_pid 2>/dev/null; exit' INT TERM EXIT

q="select coalesce(wait_event_type, 'CPU') || ':' || coalesce(wait_event, 'running'), count(*)
   from pg_stat_activity
   where state = 'active' and backend_type = 'client backend' and pid <> pg_backend_pid()
   group by 1 order by 2 desc"
while :; do
  ts=$(date +%T)
  docker exec postgres psql -U app -d catalog -AtF ' ' -c "$q" 2>/dev/null | sed "s/^/$ts /"
  sleep 0.5
done > "$out-waits.txt"
