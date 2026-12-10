# Two app servers behind a load balancer (stage 4), within a Free Trial's limits of 4 vCPUs
# and 3 public IPs per region:
#   main region  app-1, app-2 (1 vCPU each) and db-1 (2 vCPUs): 4 vCPUs, 3 public IPs
#   eastus2      loadgen-1 (4 vCPUs)
# F-series v7 vCPUs are whole cores; a D-series v7 vCPU is one of a core's two hyperthreads.
# The database stays on the size the earlier stages used.
vms = {
  app     = { count = 2, size = "Standard_F1als_v7" }
  db      = { count = 1, size = "Standard_D2als_v7" }
  loadgen = { count = 1, size = "Standard_F4als_v7", location = "eastus2" }
}
