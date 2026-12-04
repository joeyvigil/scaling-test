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
