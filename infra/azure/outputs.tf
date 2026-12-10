# Consumed by bench/cloud.sh: name => { role, public_ip, private_ip }.
output "hosts" {
  value = {
    for k, v in local.instances : k => {
      role       = v.role
      public_ip  = azurerm_public_ip.vm[k].ip_address
      private_ip = azurerm_network_interface.vm[k].private_ip_address
    }
  }
}

# Private address of the load balancer, or "" with a single app VM.
output "lb_ip" {
  value = try(azurerm_lb.app[0].private_ip_address, "")
}
