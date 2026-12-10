#!/usr/bin/env bash
# Drive a stage on Azure VMs created by infra/azure.
#
#   bench/cloud.sh plan                     show what `up` would create, without creating it
#   bench/cloud.sh up                       create the VMs (terraform apply) and wait for boot
#   bench/cloud.sh deploy STAGE PROFILE     ship the app image, run stages/STAGE/deploy.sh PROFILE
#   bench/cloud.sh bench LABEL read|write   run bench/step.sh on the load generator, fetch results
#   bench/cloud.sh chat LABEL [ARGS...]     run chat-load on the load generator (stage 6)
#   bench/cloud.sh hosts                    list VMs and their IPs
#   bench/cloud.sh ssh NAME [CMD...]        shell (or command) on a VM, e.g. app-1
#   bench/cloud.sh down                     destroy everything (terraform destroy)
#
# Env: LAYOUT=two-apps makes plan/up use infra/azure/layouts/two-apps.tfvars instead of the
# default VMs. SSH_PORT=22. VMs also accept SSH on 443, for networks where you are allowed to
# use it but port 22 is blocked.
# YES=1 skips Terraform's confirmation prompt. PGWAITS=1 makes `bench` also record
# Postgres wait events and disk stats on db-1 (bench/pg_waits.sh) into the results. Extra env for `bench` (START, STEP,
# FACTOR, SLO_MS, CONNECTIONS, ...) is passed through to step.sh.
#
# Without a loadgen VM (the default layout), the load generator runs on app-1:
# oha is pinned to CPU 1 and deploy.sh pins the app to CPU 0 ($APP_CPUSET).
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD
TF_DIR=infra/azure
KNOWN_HOSTS=$TF_DIR/.known_hosts
SSH_OPTS=(-p "${SSH_PORT:-22}" -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$ROOT/$KNOWN_HOSTS" -o ConnectTimeout=10 -o ServerAliveInterval=30)

if [[ -n ${LAYOUT:-} && ! -f $TF_DIR/layouts/$LAYOUT.tfvars ]]; then
  echo "no such layout: $TF_DIR/layouts/$LAYOUT.tfvars" >&2; exit 1
fi

log() { printf '\033[1;34m[%s]\033[0m %s\n' "$(date +%T)" "$*"; }
tf() { mise exec -- terraform -chdir="$TF_DIR" "$@"; }

hosts_json() { tf output -json hosts; }
# Names of VMs with a role, e.g. `names app` → app-1 app-2
names() { hosts_json | jq -r --arg r "$1" 'to_entries[] | select(.value.role == $r) | .key' | sort -V; }
# The load balancer's address, or nothing with a single app VM.
lb_ip() { tf output -raw lb_ip; }
pub()  { hosts_json | jq -r --arg n "$1" '.[$n].public_ip'; }
priv() { hosts_json | jq -r --arg n "$1" '.[$n].private_ip'; }
# The VM that generates load: a loadgen VM if there is one, otherwise app-1 (co-located).
loadgen() { local n; n=$(names loadgen | head -1); [[ -n $n ]] && echo "$n" || names app | head -1; }
colocated() { [[ -z $(names loadgen) ]]; }
# Run a command on a VM: on NAME CMD...
on() { local n=$1; shift; ssh "${SSH_OPTS[@]}" "bench@$(pub "$n")" "$@"; }

tf_vars() {
  local sub ip
  sub=$(az account show --query id -o tsv) || { echo "run: az login" >&2; exit 1; }
  ip=$(curl -fsS https://api.ipify.org) || { echo "could not determine your public IP" >&2; exit 1; }
  echo "-var=subscription_id=$sub" "-var=admin_ssh_cidr=$ip/32"
  if [[ -n ${LAYOUT:-} ]]; then echo "-var-file=layouts/$LAYOUT.tfvars"; fi
}

cmd_plan() {
  tf init -input=false >/dev/null
  # shellcheck disable=SC2046
  tf plan -input=false $(tf_vars)
}

cmd_up() {
  # shellcheck disable=SC2046
  tf init -input=false >/dev/null
  # shellcheck disable=SC2046
  tf apply -input=false ${YES:+-auto-approve} $(tf_vars)
  log "waiting for cloud-init on every VM"
  for n in $(hosts_json | jq -r 'keys[]'); do
    local tries=0
    until on "$n" true 2>/dev/null; do
      (( ++tries < 60 )) || { echo "$n: no SSH on port ${SSH_PORT:-22} after 5 min (is outbound SSH blocked on this network?)" >&2; exit 1; }
      sleep 5
    done
    on "$n" 'cloud-init status --wait >/dev/null; test -f /var/lib/cloud/bench-ready' && log "$n ready ($(pub "$n") / $(priv "$n"))"
  done
}

cmd_down() {
  # shellcheck disable=SC2046
  tf destroy -input=false ${YES:+-auto-approve} $(tf_vars)
  rm -f "$KNOWN_HOSTS"
}

cmd_hosts() { hosts_json | jq -r 'to_entries[] | "\(.key)\t\(.value.public_ip)\t\(.value.private_ip)"' | sort -V | column -t; }

cmd_deploy() {
  local stage=${1:?stage, e.g. 00-single-node} profile=${2:?profile, e.g. postgres}
  local dir="stages/$stage"
  [[ -f $dir/deploy.sh ]] || { echo "$dir/deploy.sh not found" >&2; exit 1; }
  # A stage runs app/ unless its app-dir file names another directory, whose image then also
  # goes to the load generator (it contains the matching load tool).
  local app_dir=app image=scaling-catalog to; to=$(names app)
  if [[ -f $dir/app-dir ]]; then
    app_dir=$(<"$dir/app-dir") image=scaling-$(<"$dir/app-dir")
    to+=" $(loadgen)"
  fi
  log "building $app_dir image locally"
  docker build -q -t "$image" "$app_dir" >/dev/null
  for n in $to; do
    log "shipping image to $n"
    docker save "$image" | gzip -1 | on "$n" 'gunzip | docker load -q' >/dev/null
  done
  # deploy.sh is sourced so it can use on/priv/names. It should leave the target URL in TARGET.
  # APP_CPUSET keeps the app off the load generator's CPU when they share app-1.
  TARGET="" APP_CPUSET=""
  if colocated; then APP_CPUSET="--cpuset-cpus=0"; log "no loadgen VM: app pinned to CPU 0, load generator to CPU 1"; fi
  # shellcheck source=/dev/null
  source "$dir/deploy.sh" "$profile"
  [[ -n $TARGET ]] || { echo "$dir/deploy.sh did not set TARGET" >&2; exit 1; }
  log "waiting for $TARGET/health (as seen from the load generator)"
  local lg; lg=$(loadgen)
  on "$lg" "for i in \$(seq 600); do curl -sf ${TARGET%%,*}/health >/dev/null && exit 0; sleep 1; done; exit 1"
  echo "$TARGET" > "$TF_DIR/.target"
  log "deployed $stage/$profile → $TARGET"
}

# Run a command in ~/scaling on a VM and print its output, returning its exit code. It is
# detached on the VM and followed from here, so losing the SSH connection doesn't end it:
# reconnect and carry on.
run_detached() {
  local vm=$1 cmd=$2
  on "$vm" 'mkdir -p ~/scaling && cd ~/scaling && rm -f run.exit run.log && cat > run.sh' <<RUN
$cmd
echo \$? > run.exit
RUN
  on "$vm" 'cd ~/scaling && setsid nohup bash run.sh > run.log 2>&1 < /dev/null &'
  local rc="" out new seen=0 fails=0
  while [[ -z $rc ]]; do
    sleep 5
    # First line: exit code, if finished (read before the log, so the log is complete).
    if out=$(on "$vm" "cd ~/scaling && echo \"rc=\$(cat run.exit 2>/dev/null)\" && tail -n +$((seen + 1)) run.log"); then
      fails=0 rc=${out%%$'\n'*} rc=${rc#rc=}
      if [[ $out == *$'\n'* ]]; then
        new=${out#*$'\n'}
        printf '%s\n' "$new"
        seen=$((seen + $(wc -l <<<"$new")))
      fi
    else
      fails=$((fails + 1))
      log "lost contact with $vm, retrying ($fails)"
      (( fails < 30 )) || { echo "gave up on $vm; the run may still be going there" >&2; return 1; }
    fi
  done
  return "$rc"
}

cmd_chat() {
  local label=${1:?label}; shift
  local lg out rc=0; lg=$(loadgen)
  out=results/$(date -u +%Y%m%d-%H%M%S)-$label-chat
  mkdir -p "$out"
  echo "chat-load $*" > "$out/log.txt"
  run_detached "$lg" "docker run --rm --network host --ulimit nofile=1000000:1000000 scaling-chat chat-load --urls $(cat "$TF_DIR/.target") $*" | tee -a "$out/log.txt" || rc=$?
  for n in $(names app); do on "$n" 'docker logs chat 2>&1; docker inspect chat --format "state: {{.State.Status}} oom-killed: {{.State.OOMKilled}} exit: {{.State.ExitCode}}"' > "$out/chat-$n.log" || true; done
  log "done → $out"
  return "$rc"
}

cmd_bench() {
  local label=${1:?label} scenario=${2:-read}
  local lg target stats_hosts="" passthru=()
  lg=$(loadgen)
  target=$(cat "$TF_DIR/.target" 2>/dev/null) || { echo "deploy a stage first" >&2; exit 1; }
  for n in $(hosts_json | jq -r 'to_entries[] | select(.value.role != "loadgen") | .key'); do
    stats_hosts+="$n=$(priv "$n") "
  done
  colocated && : "${LOADGEN_CPU:=1}"
  for v in START FACTOR STEP WARMUP SLO_MS MAX_ERR CONNECTIONS LOADGEN_CPU STATS_INTERVAL MAX_RATE; do
    [[ -n ${!v:-} ]] && passthru+=("$v=${!v}")
  done
  # The load generator samples CPU on the other VMs over SSH with its own key, so this
  # doesn't depend on an SSH agent on your machine.
  local key
  key=$(on "$lg" 'test -f ~/.ssh/id_ed25519 || ssh-keygen -q -t ed25519 -N "" -f ~/.ssh/id_ed25519; cat ~/.ssh/id_ed25519.pub')
  for n in $(hosts_json | jq -r 'keys[]'); do
    on "$n" "grep -qxF '$key' ~/.ssh/authorized_keys || echo '$key' >> ~/.ssh/authorized_keys"
  done
  local db=""
  if [[ -n ${PGWAITS:-} ]]; then
    db=$(names db | head -1)
    log "sampling Postgres waits on $db"
    on "$db" 'mkdir -p ~/scaling/bench && cat > ~/scaling/bench/pg_waits.sh && chmod +x ~/scaling/bench/pg_waits.sh' < bench/pg_waits.sh
    on "$db" 'rm -f ~/pgdiag-*; nohup ~/scaling/bench/pg_waits.sh ~/pgdiag >/dev/null 2>&1 & echo $! > ~/pgdiag.pid'
  fi
  log "syncing bench/ to $lg"
  tar -cz bench | on "$lg" 'rm -rf ~/scaling && mkdir -p ~/scaling/results && tar -xz -C ~/scaling'
  local rc=0
  run_detached "$lg" "env TARGET=$target STATS=${STATS:-ssh} STATS_HOSTS='${stats_hosts% }' ${passthru[*]} bench/step.sh '$label' '$scenario'" || rc=$?
  log "fetching results"
  on "$lg" 'cd ~/scaling/results && tar -cz .' | tar -xz -C results
  local dir; dir=$(ls -d results/*-"$label-$scenario" | tail -1)
  # Each container's log covers the whole deployment; with DIAG=1 it has per-second timings.
  local c
  for n in $(names app); do
    for c in $(on "$n" "docker ps --format '{{.Names}}'"); do
      on "$n" "docker logs $c 2>&1" > "$dir/$c-$n.log" || true
    done
  done
  if [[ -n $db ]]; then
    on "$db" 'kill $(cat ~/pgdiag.pid) 2>/dev/null; sleep 1; cd ~ && tar -cz pgdiag-*' | tar -xz -C "$dir"
    log "Postgres waits → $dir/pgdiag-waits.txt, disk → $dir/pgdiag-iostat.txt"
  fi
  return "$rc"
}

cmd_ssh() { local n=${1:?name}; shift; ssh -A "${SSH_OPTS[@]}" "bench@$(pub "$n")" "$@"; }

case ${1:-} in
  plan|up|down|hosts|deploy|bench|chat|ssh) c=$1; shift; "cmd_$c" "$@" ;;
  *) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 1 ;;
esac
