# One app server with a load generator on its own VM in another region (stage 6, chat). Sizes
# as in two-apps.tfvars; no load balancer.
vms = {
  app     = { count = 1, size = "Standard_F1als_v7" }
  db      = { count = 1, size = "Standard_D2als_v7" }
  loadgen = { count = 1, size = "Standard_F4als_v7", location = "eastus2" }
}
