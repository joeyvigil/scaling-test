#!/usr/bin/env bash
# Find the highest request rate a deployment sustains within the latency target.
#
# Usage: bench/step.sh LABEL [read|write]
#
# Runs fixed-rate load (open model, latency-corrected) in steps that grow by FACTOR
# until a step misses the target: p99 > SLO_MS, errors > MAX_ERR, or achieved rate
# below 95% of the offered rate. Capacity is the last rate that passed.
#
# Env:
#   TARGET=http://127.0.0.1:18081   base URL of the deployment
#   START=500 FACTOR=1.4            first rate (req/s) and growth per step
#   MAX_RATE=                       stop after the last step at or below this rate (e.g.
#                                   START=6000 MAX_RATE=6000 STEP=180s holds one rate)
#   STEP=30s WARMUP=60s             measured time per step, warmup at START (15s wasn't
#                                   enough after a fresh 1M-row load: the first step's
#                                   p99 came out 3-5x high)
#   SLO_MS=50 MAX_ERR=0.01          the latency/error target
#   CONNECTIONS=512                 oha connection cap (must exceed rate x latency, but far
#                                   too many distorts: one server at 39,062 reads/s gave
#                                   p99 7 ms with 500 connections, 59-110 ms with 2,000)
#   LOADGEN_CPU=                    pin oha to these CPUs (taskset), when set
#   STATS_INTERVAL=5                seconds between `docker stats` samples (each sample
#                                   spawns processes; a tight loop was itself a suspect
#                                   for latency stalls on the load generator's VM)
#   STATS=docker                    sample `docker stats` for containers whose name matches
#   STATS_FILTER=scaling            (STATS=none turns sampling off)
#   STATS=ssh STATS_HOSTS="app-1=10.0.1.4 db-1=10.0.1.5"
#                                   sample whole-machine CPU on other machines over SSH
set -euo pipefail
cd "$(dirname "$0")/.."

LABEL=${1:?usage: bench/step.sh LABEL [read|write]}
SCENARIO=${2:-read}
TARGET=${TARGET:-http://127.0.0.1:18081}
START=${START:-500}
FACTOR=${FACTOR:-1.4}
STEP=${STEP:-30s}
WARMUP=${WARMUP:-60s}
SLO_MS=${SLO_MS:-50}
MAX_ERR=${MAX_ERR:-0.01}
CONNECTIONS=${CONNECTIONS:-512}
MAX_RATE=${MAX_RATE:-}
LOADGEN_CPU=${LOADGEN_CPU:-}
STATS=${STATS:-docker}
STATS_FILTER=${STATS_FILTER:-scaling}
STATS_HOSTS=${STATS_HOSTS:-}
STATS_INTERVAL=${STATS_INTERVAL:-5}

for bin in oha jq curl python3; do command -v "$bin" >/dev/null || { echo "missing $bin" >&2; exit 1; }; done
curl -sf "$TARGET/health" >/dev/null || { echo "$TARGET/health is not answering" >&2; exit 1; }

# Each connection is an open file; the usual soft limit of 1024 is too low for CONNECTIONS
# in the thousands.
ulimit -n "$(ulimit -Hn)" 2>/dev/null || true

OUT="results/$(date +%Y%m%d-%H%M%S)-$LABEL-$SCENARIO"
mkdir -p "$OUT"
log() { printf '\033[1;34m[%s]\033[0m %s\n' "$(date +%T)" "$*"; }

python3 bench/gen_load.py "$TARGET" "$OUT/load" >/dev/null
{
  echo "label: $LABEL  scenario: $SCENARIO  target: $TARGET"
  echo "slo: p99<=${SLO_MS}ms errors<=${MAX_ERR}  step: $STEP  connections: $CONNECTIONS"
  echo "date: $(date -Is)"
  echo "host: $(uname -srm)  cpus: $(nproc)"
  echo "oha: $(oha --version)"
} > "$OUT/env.txt"

args=(--no-tui -c "$CONNECTIONS" --latency-correction --wait-ongoing-requests-after-deadline)
if [[ $SCENARIO == read ]]; then
  args+=(--urls-from-file "$OUT/load/reads.txt")
  url=""
else
  args+=(-m POST -T application/json -Z "$OUT/load/orders.txt")
  url="$TARGET/orders"
fi
# Runs on each STATS_HOSTS machine for STATS=ssh: whole-machine busy % once a second, as
# "app-1/vm 87% -" lines, using only shell built-ins over one lasting connection. This used
# to log in and run `docker stats` every few seconds; on a 1-vCPU app server that alone took
# p99 from 6.5 to 57 ms at 30,516 reads/s (stage 5).
REMOTE_CPU='read -r _ a b c d e f g h _ </proc/stat; t=$((a+b+c+d+e+f+g+h)); i=$((d+e))
while sleep 1; do read -r _ a b c d e f g h _ </proc/stat; T=$((a+b+c+d+e+f+g+h)); I=$((d+e))
echo "$0/vm $((T>t ? 100*(T-t-I+i)/(T-t) : 0))% -" || exit; t=$T; i=$I; done'

# Busy % of the load generator's core (LOADGEN_CPU when it is a single CPU, else the whole
# machine), once a second, as "loadgen/cpuN 87.0% -" lines in the step's stats file. If
# this nears 100% the load generator, not the target, may be what limits the step.
loadgen_sampler() {
  local key=cpu a b
  [[ $LOADGEN_CPU =~ ^[0-9]+$ ]] && key=cpu$LOADGEN_CPU
  a=$(grep "^$key " /proc/stat)
  while sleep 1; do
    b=$(grep "^$key " /proc/stat)
    awk -v a="$a" -v b="$b" -v k="$key" 'BEGIN {
      split(a, x); split(b, y); t = 0
      for (j = 2; j <= 9; j++) t += y[j] - x[j]          # user .. steal
      idle = (y[5] - x[5]) + (y[6] - x[6])                # idle + iowait
      printf "loadgen/%s %.1f%% -\n", k, t ? 100 * (t - idle) / t : 0 }'
    a=$b
  done
}

run_oha() { # rate duration [extra args...]
  local rate=$1 dur=$2; shift 2
  local pin=(); [[ -n $LOADGEN_CPU ]] && pin=(taskset -c "$LOADGEN_CPU")
  "${pin[@]}" oha "${args[@]}" -q "$rate" -z "$dur" "$@" ${url:+"$url"}
}

log "$LABEL/$SCENARIO: warmup $WARMUP at $START req/s"
run_oha "$START" "$WARMUP" >/dev/null

echo "rate,achieved_rps,p50_ms,p99_ms,p999_ms,error_rate,pass,stats" > "$OUT/steps.csv"
rate=$START capacity=0
while :; do
  stats_file="$OUT/stats-$rate.txt"; : > "$stats_file"
  samplers=()
  fmt='{{.Name}} {{.CPUPerc}} {{.MemUsage}}'
  if [[ $STATS == docker ]]; then
    mapfile -t cids < <(docker ps -q --filter "name=$STATS_FILTER")
    ( while :; do
        docker stats --no-stream --format "$fmt" "${cids[@]}" >>"$stats_file" 2>/dev/null || true
        sleep "$STATS_INTERVAL"
      done ) &
    samplers+=($!)
  elif [[ $STATS == ssh ]]; then
    for h in $STATS_HOSTS; do
      name=${h%%=*} ip=${h#*=}
      ssh -o StrictHostKeyChecking=accept-new -o ConnectTimeout=5 "bench@$ip" \
        "timeout 900 bash -c '$REMOTE_CPU' $name" >>"$stats_file" 2>/dev/null &
      samplers+=($!)
    done
  fi
  loadgen_sampler >>"$stats_file" &
  samplers+=($!)
  run_oha "$rate" "$STEP" --output-format json > "$OUT/step-$rate.json" || true
  # `|| true`: pkill fails when the sampler is between commands, and set -e would then
  # end the run and leave the sampler running.
  for pid in "${samplers[@]}"; do
    kill "$pid" 2>/dev/null || true; pkill -P "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
  done

  # Average CPU per container over the step, e.g. "app:180% postgres:95%".
  stats=$(awk '{c=$2; gsub(/%/,"",c); cpu[$1]+=c; n[$1]++}
               END {for (k in cpu) printf "%s:%.0f%% ", k, cpu[k]/n[k]}' "$stats_file" | sed 's/ $//')

  read -r achieved p50 p99 p999 err < <(jq -r '
      def ms: . * 1000 | . * 100 | round / 100;
      [ (.summary.requestsPerSec | round),
        (.latencyPercentiles.p50 // 0 | ms), (.latencyPercentiles.p99 // 0 | ms),
        (.latencyPercentiles["p99.9"] // 0 | ms),
        ( ([.statusCodeDistribution | to_entries[] | select(.key | test("^2") | not) | .value] | add // 0)
          + ([.errorDistribution | to_entries[] | .value] | add // 0) ) as $bad
        | ($bad / ([(.statusCodeDistribution | to_entries[] | .value)] + [$bad] | add | if . == 0 then 1 else . end)
           | . * 10000 | round / 10000)
      ] | @tsv' "$OUT/step-$rate.json")

  pass=$(awk -v a="$achieved" -v r="$rate" -v p="$p99" -v e="$err" -v s="$SLO_MS" -v m="$MAX_ERR" \
    'BEGIN { print (p <= s && e <= m && a >= 0.95 * r) ? "yes" : "no" }')
  echo "$rate,$achieved,$p50,$p99,$p999,$err,$pass,$stats" >> "$OUT/steps.csv"
  log "$(printf '%7s req/s offered  %7s achieved  p99 %8s ms  errors %-7s %-3s  %s' "$rate" "$achieved" "$p99" "$err" "$pass" "$stats")"

  [[ $pass == yes ]] || break
  capacity=$rate
  rate=$(awk -v r="$rate" -v f="$FACTOR" 'BEGIN { printf "%d", r * f }')
  [[ -n $MAX_RATE ]] && (( rate > MAX_RATE )) && break
done

echo "capacity: $capacity req/s (p99 <= ${SLO_MS} ms)" | tee -a "$OUT/env.txt"
log "done → $OUT"
