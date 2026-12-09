locals {
  # Flatten { app = { count = 2 } } into app-1, app-2, ...
  instances = merge([
    for role, v in var.vms : {
      for i in range(v.count) : "${role}-${i + 1}" => { role = role, size = v.size }
    }
  ]...)
}

resource "azurerm_resource_group" "rg" {
  name     = "${var.prefix}-rg"
  location = var.location
}

resource "azurerm_virtual_network" "net" {
  name                = "${var.prefix}-net"
  resource_group_name = azurerm_resource_group.rg.name
  location            = azurerm_resource_group.rg.location
  address_space       = ["10.0.0.0/16"]
}

resource "azurerm_subnet" "main" {
  name                 = "main"
  resource_group_name  = azurerm_resource_group.rg.name
  virtual_network_name = azurerm_virtual_network.net.name
  address_prefixes     = ["10.0.1.0/24"]
}

# Azure's default rules already allow all traffic inside the virtual network, so the
# VMs reach each other on any port. From the internet, only SSH (ports 22 and 443) from
# your IP.
resource "azurerm_network_security_group" "nsg" {
  name                = "${var.prefix}-nsg"
  resource_group_name = azurerm_resource_group.rg.name
  location            = azurerm_resource_group.rg.location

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
  subnet_id                 = azurerm_subnet.main.id
  network_security_group_id = azurerm_network_security_group.nsg.id
}

resource "azurerm_public_ip" "vm" {
  for_each            = local.instances
  name                = "${var.prefix}-${each.key}-ip"
  resource_group_name = azurerm_resource_group.rg.name
  location            = azurerm_resource_group.rg.location
  allocation_method   = "Static"
  sku                 = "Standard"
}

resource "azurerm_network_interface" "vm" {
  for_each            = local.instances
  name                = "${var.prefix}-${each.key}-nic"
  resource_group_name = azurerm_resource_group.rg.name
  location            = azurerm_resource_group.rg.location
  # Bypasses the host's virtual switch for lower, steadier latency between VMs.
  accelerated_networking_enabled = true

  ip_configuration {
    name                          = "main"
    subnet_id                     = azurerm_subnet.main.id
    private_ip_address_allocation = "Dynamic"
    public_ip_address_id          = azurerm_public_ip.vm[each.key].id
  }
}

resource "azurerm_linux_virtual_machine" "vm" {
  for_each              = local.instances
  name                  = "${var.prefix}-${each.key}"
  computer_name         = each.key
  resource_group_name   = azurerm_resource_group.rg.name
  location              = azurerm_resource_group.rg.location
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
# diagnostics, README); Azure advises uncached data disks for database logs.
resource "azurerm_managed_disk" "data" {
  for_each             = { for k, v in local.instances : k => v if v.role == "db" }
  name                 = "${var.prefix}-${each.key}-data"
  resource_group_name  = azurerm_resource_group.rg.name
  location             = azurerm_resource_group.rg.location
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
