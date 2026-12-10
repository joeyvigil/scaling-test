variable "subscription_id" {
  description = "Azure subscription to deploy into (az account show --query id -o tsv)."
  type        = string
}

variable "location" {
  description = "Main Azure region: the app and database VMs, so their traffic stays on one regional network."
  type        = string
  default     = "eastus"
}

variable "prefix" {
  description = "Name prefix for every resource."
  type        = string
  default     = "scaling"
}

variable "admin_ssh_cidr" {
  description = "Only this address range may SSH in (your public IP as x.x.x.x/32)."
  type        = string
}

variable "ssh_public_key_path" {
  type    = string
  default = "~/.ssh/id_ed25519.pub"
}

# One entry per VM. Changing a count or size and re-running `terraform apply` is how a
# stage adds capacity. Sizes are non-burstable on purpose: burstable (B-series) VMs
# throttle under sustained load and would make the numbers meaningless.
#
# The default has no dedicated load generator: bench/cloud.sh runs it on app-1, pinned to
# CPU 1 with the app on CPU 0. Those are two hyperthreads of one physical core.
#
# A Free Trial allows 4 vCPUs *per region* and cannot raise that, so a role can set its own
# `location`: each region gets its own network, peered with the others. See
# layouts/two-apps.tfvars (LAYOUT=two-apps bench/cloud.sh up).
variable "vms" {
  description = "VM role => { count, size, location (default: var.location) }."
  type = map(object({
    count    = number
    size     = string
    location = optional(string)
  }))
  default = {
    app = { count = 1, size = "Standard_D2als_v7" }
    db  = { count = 1, size = "Standard_D2als_v7" }
  }
}

variable "db_data_disk_gb" {
  description = "Size of each database VM's data disk (Premium SSD, host caching off)."
  type        = number
  default     = 64
}
