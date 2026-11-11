terraform {
  backend "local" {}
  required_version = ">= 1.13.0"
  required_providers {
    proxmox = {
      source  = "bpg/proxmox"
      version = "0.116.0"
    }
  }
}

provider "proxmox" {
  endpoint = var.proxmox_endpoint
  insecure = var.proxmox_insecure
}

locals {
  node_name    = "pve"
  gateway      = var.network_gateway
  template_id  = 199
  pool_id      = "agent-boxes"
  datastore_id = "fast"
  thin_store   = "ssd-thin"
  thin_from    = 3
  vm_id_base   = 200
  cores        = 2
  memory_mib   = 4096
  disk_gib     = 40
  boxes        = toset([for i in range(var.box_count) : tostring(i + 1)])
}

resource "proxmox_virtual_environment_vm" "box" {
  for_each = local.boxes

  name            = "box-${each.key}"
  node_name       = local.node_name
  vm_id           = local.vm_id_base + tonumber(each.key)
  pool_id         = local.pool_id
  tags            = ["swarm", "box"]
  started         = true
  on_boot         = false
  stop_on_destroy = true
  scsi_hardware   = "virtio-scsi-pci"
  boot_order      = ["scsi0"]

  timeout_clone    = 900
  timeout_start_vm = 300
  timeout_stop_vm  = 120

  clone {
    vm_id        = local.template_id
    node_name    = local.node_name
    datastore_id = tonumber(each.key) >= local.thin_from ? null : local.datastore_id
    full         = tonumber(each.key) < local.thin_from
    retries      = 2
  }

  operating_system {
    type = "l26"
  }

  agent {
    enabled = false
  }

  cpu {
    type  = "host"
    cores = local.cores
  }

  memory {
    dedicated = local.memory_mib
    floating  = 0
  }

  disk {
    interface    = "scsi0"
    datastore_id = tonumber(each.key) >= local.thin_from ? local.thin_store : local.datastore_id
    size         = local.disk_gib
    discard      = "on"
    ssd          = true
  }

  network_device {
    bridge      = "vmbr0"
    model       = "virtio"
    mac_address = format("BC:24:11:00:01:%02d", tonumber(each.key))
  }

  initialization {
    datastore_id = tonumber(each.key) >= local.thin_from ? local.thin_store : local.datastore_id
    interface    = "ide2"
    dns {
      servers = [local.gateway]
    }
    ip_config {
      ipv4 {
        address = "dhcp"
      }
    }
  }

  lifecycle {
    ignore_changes = [initialization[0].user_account]
  }
}

output "boxes" {
  description = "Box name to VM ID."
  value       = { for vm in proxmox_virtual_environment_vm.box : vm.name => vm.vm_id }
}

output "box_names" {
  description = "Box names, sorted as strings."
  value       = sort([for vm in proxmox_virtual_environment_vm.box : vm.name])
}
