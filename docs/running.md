# Running it yourself

## On Azure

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

## On your own machine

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

## Redrawing the figures

```bash
python3 docs/figures.py     # writes docs/img/*.svg, light and dark
```
