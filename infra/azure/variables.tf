variable "subscription_id" {
  description = "Azure subscription to deploy into (az account show --query id -o tsv)."
  type        = string
}

variable "location" {
  description = "Azure region. All VMs share it so traffic stays on one regional network."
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
variable "vms" {
  description = "VM role => { count, size }."
  type = map(object({
    count = number
    size  = string
  }))
  default = {
    loadgen = { count = 1, size = "Standard_D2als_v6" }
    app     = { count = 1, size = "Standard_D2als_v6" }
    db      = { count = 1, size = "Standard_D2als_v6" }
  }
}
