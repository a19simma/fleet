terraform {
  required_version = ">= 1.13.0"
  required_providers {
    proxmox = {
      source  = "bpg/proxmox"
      version = "0.116.0"
    }
  }
}

provider "proxmox" {
  endpoint = "https://192.168.1.2:8006/"
  insecure = true
}

variable "ssh_public_key" {
  type        = string
  description = "Public key authorised for the agent user. The swarm:template task sets it from ~/.ssh/id_ed25519.pub."
}

locals {
  node_name   = "pve"
  gateway     = "192.168.1.1"
  template_id = 199
  image_dir   = "https://cloud.debian.org/images/cloud/trixie/20261015-2632"
  image       = "debian-13-genericcloud-amd64-20261015-2632.qcow2"
  image_sum   = "7f1d06b629fa01241ec5817735777d0554554ff8c8d9dc27f9eac65ba3c3a6f859deb6079ebc9c65795d1955abd00a77aa3ff9cb84ae6307dfbbd8b2e398dab2"
}

resource "proxmox_download_file" "debian" {
  node_name          = local.node_name
  datastore_id       = "local"
  content_type       = "import"
  url                = "${local.image_dir}/${local.image}"
  file_name          = "agent-${local.image}"
  checksum           = local.image_sum
  checksum_algorithm = "sha512"
  overwrite          = false
}

resource "proxmox_virtual_environment_vm" "template" {
  name            = "agent-template"
  node_name       = local.node_name
  vm_id           = local.template_id
  pool_id         = "agent-boxes"
  started         = true
  on_boot         = false
  stop_on_destroy = true
  tags            = ["swarm", "template"]
  scsi_hardware   = "virtio-scsi-pci"
  boot_order      = ["scsi0"]

  operating_system {
    type = "l26"
  }

  agent {
    enabled = false
  }

  cpu {
    type  = "host"
    cores = 2
  }

  memory {
    dedicated = 4096
    floating  = 0
  }

  disk {
    interface    = "scsi0"
    datastore_id = "fast"
    import_from  = proxmox_download_file.debian.id
    size         = 40
    discard      = "on"
    ssd          = true
  }

  network_device {
    bridge      = "vmbr0"
    model       = "virtio"
    mac_address = "BC:24:11:00:01:89"
  }

  initialization {
    datastore_id = "fast"
    interface    = "ide2"
    dns {
      servers = [local.gateway]
    }
    ip_config {
      ipv4 {
        address = "192.168.1.89/24"
        gateway = local.gateway
      }
    }
    user_account {
      username = "agent"
      keys     = [trimspace(var.ssh_public_key)]
    }
  }

  lifecycle {
    ignore_changes = [started, template]
  }
}
