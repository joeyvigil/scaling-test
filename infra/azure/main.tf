locals {
  # Flatten { app = { count = 2 } } into app-1, app-2, ...
  instances = merge([
    for role, v in var.vms : {
      for i in range(v.count) : "${role}-${i + 1}" => {
        role     = role
        size     = v.size
        location = coalesce(v.location, var.location)
      }
    }
  ]...)

  # Region => number, used for its address range (10.<number>.0.0/16). The main region is 0.
  regions = concat([var.location], sort(setsubtract([for v in local.instances : v.location], [var.location])))
  region  = { for i, r in local.regions : r => i }
  # Every ordered pair of regions: peering has to be declared from both sides.
  peerings = merge([for a in local.regions : { for b in local.regions : "${a}-${b}" => { from = a, to = b } if a != b }]...)

  apps = { for k, v in local.instances : k => v if v.role == "app" }
}

resource "azurerm_resource_group" "rg" {
  name     = "${var.prefix}-rg"
  location = var.location
}

resource "azurerm_virtual_network" "net" {
  for_each            = local.region
  name                = "${var.prefix}-net-${each.key}"
  resource_group_name = azurerm_resource_group.rg.name
  location            = each.key
  address_space       = ["10.${each.value}.0.0/16"]
}

resource "azurerm_subnet" "main" {
  for_each             = local.region
  name                 = "main"
  resource_group_name  = azurerm_resource_group.rg.name
  virtual_network_name = azurerm_virtual_network.net[each.key].name
  address_prefixes     = ["10.${each.value}.1.0/24"]
}

# Private connection between regions, over Azure's backbone. Billed per GB in each
# direction, unlike traffic within a region.
resource "azurerm_virtual_network_peering" "region" {
  for_each                  = local.peerings
  name                      = "to-${each.value.to}"
  resource_group_name       = azurerm_resource_group.rg.name
  virtual_network_name      = azurerm_virtual_network.net[each.value.from].name
  remote_virtual_network_id = azurerm_virtual_network.net[each.value.to].id

  # Adding a subnet or its security group puts the network back into "updating", and Azure
  # refuses to peer a network in that state.
  depends_on = [azurerm_subnet_network_security_group_association.main]
}

# Azure's default rules already allow all traffic inside the virtual network and from
# peered ones, so the VMs reach each other on any port. From the internet, only SSH (ports
# 22 and 443) from your IP.
resource "azurerm_network_security_group" "nsg" {
  for_each            = local.region
  name                = "${var.prefix}-nsg-${each.key}"
  resource_group_name = azurerm_resource_group.rg.name
  location            = each.key

  security_rule {
    name                       = "ssh-admin"
    priority                   = 100
    direction                  = "Inbound"
    access                     = "Allow"
    protocol                   = "Tcp"
    source_port_range          = "*"
    destination_port_ranges    = ["22", "443"] # sshd listens on both; see cloud-init.yaml
    source_address_prefix      = var.admin_ssh_cidr
    destination_address_prefix = "*"
  }
}

resource "azurerm_subnet_network_security_group_association" "main" {
  for_each                  = local.region
  subnet_id                 = azurerm_subnet.main[each.key].id
  network_security_group_id = azurerm_network_security_group.nsg[each.key].id
}

resource "azurerm_public_ip" "vm" {
  for_each            = local.instances
  name                = "${var.prefix}-${each.key}-ip"
  resource_group_name = azurerm_resource_group.rg.name
  location            = each.value.location
  allocation_method   = "Static"
  sku                 = "Standard"
}

resource "azurerm_network_interface" "vm" {
  for_each            = local.instances
  name                = "${var.prefix}-${each.key}-nic"
  resource_group_name = azurerm_resource_group.rg.name
  location            = each.value.location
  # Bypasses the host's virtual switch for lower, steadier latency between VMs.
  accelerated_networking_enabled = true

  ip_configuration {
    name                          = "main"
    subnet_id                     = azurerm_subnet.main[each.value.location].id
    private_ip_address_allocation = "Dynamic"
    public_ip_address_id          = azurerm_public_ip.vm[each.key].id
  }
}

resource "azurerm_linux_virtual_machine" "vm" {
  for_each              = local.instances
  name                  = "${var.prefix}-${each.key}"
  computer_name         = each.key
  resource_group_name   = azurerm_resource_group.rg.name
  location              = each.value.location
  size                  = each.value.size
  admin_username        = "bench"
  network_interface_ids = [azurerm_network_interface.vm[each.key].id]
  custom_data           = base64encode(templatefile("${path.module}/cloud-init.yaml", { role = each.value.role }))
  # v6/v7 sizes attach disks over NVMe only; the provider defaults to SCSI.
  disk_controller_type = "NVMe"

  admin_ssh_key {
    username   = "bench"
    public_key = file(pathexpand(var.ssh_public_key_path))
  }

  os_disk {
    caching              = "ReadWrite"
    storage_account_type = "Premium_LRS"
    disk_size_gb         = 64
  }

  source_image_reference {
    publisher = "Canonical"
    offer     = "ubuntu-24_04-lts"
    sku       = "server"
    version   = "latest"
  }
}

# Database VMs keep Postgres's data on their own disk with host caching off. On the OS disk,
# whose host cache is ReadWrite, write-ahead-log flushes sometimes took 50-170 ms (stage 1
# diagnostics, docs/findings.md); Azure advises uncached data disks for database logs.
resource "azurerm_managed_disk" "data" {
  for_each             = { for k, v in local.instances : k => v if v.role == "db" }
  name                 = "${var.prefix}-${each.key}-data"
  resource_group_name  = azurerm_resource_group.rg.name
  location             = each.value.location
  storage_account_type = "Premium_LRS"
  create_option        = "Empty"
  disk_size_gb         = var.db_data_disk_gb
}

resource "azurerm_virtual_machine_data_disk_attachment" "data" {
  for_each           = azurerm_managed_disk.data
  managed_disk_id    = each.value.id
  virtual_machine_id = azurerm_linux_virtual_machine.vm[each.key].id
  lun                = 0
  caching            = "None"
}

# With more than one app VM, a private load balancer spreads connections over the apps that
# answer /health. It works per connection, not per request, and runs in Azure's network
# rather than on a VM, so it takes none of the vCPU quota.
resource "azurerm_lb" "app" {
  count               = length(local.apps) > 1 ? 1 : 0
  name                = "${var.prefix}-lb"
  resource_group_name = azurerm_resource_group.rg.name
  location            = var.location
  sku                 = "Standard"

  frontend_ip_configuration {
    name                          = "app"
    subnet_id                     = azurerm_subnet.main[var.location].id
    private_ip_address_allocation = "Dynamic"
  }
}

resource "azurerm_lb_backend_address_pool" "app" {
  count           = length(azurerm_lb.app)
  name            = "app"
  loadbalancer_id = azurerm_lb.app[0].id
}

resource "azurerm_network_interface_backend_address_pool_association" "app" {
  for_each                = length(local.apps) > 1 ? local.apps : {}
  network_interface_id    = azurerm_network_interface.vm[each.key].id
  ip_configuration_name   = "main"
  backend_address_pool_id = azurerm_lb_backend_address_pool.app[0].id
}

resource "azurerm_lb_probe" "app" {
  count               = length(azurerm_lb.app)
  name                = "health"
  loadbalancer_id     = azurerm_lb.app[0].id
  protocol            = "Http"
  port                = 8080
  request_path        = "/health"
  interval_in_seconds = 5
}

resource "azurerm_lb_rule" "app" {
  count                          = length(azurerm_lb.app)
  name                           = "http"
  loadbalancer_id                = azurerm_lb.app[0].id
  protocol                       = "Tcp"
  frontend_port                  = 8080
  backend_port                   = 8080
  frontend_ip_configuration_name = "app"
  backend_address_pool_ids       = [azurerm_lb_backend_address_pool.app[0].id]
  probe_id                       = azurerm_lb_probe.app[0].id
}
