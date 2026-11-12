variable "proxmox_endpoint" {
  type        = string
  description = "Proxmox API URL. Fed from fnox as TF_VAR_proxmox_endpoint."
  sensitive   = true
}

variable "network_gateway" {
  type        = string
  description = "Gateway address, also used as the DNS server. Fed from fnox as TF_VAR_network_gateway."
}

variable "proxmox_insecure" {
  type        = bool
  default     = true
  description = "Skip TLS verification: the Proxmox API uses a self-signed certificate."
}

variable "box_count" {
  type        = number
  default     = 10
  description = "Number of Boxes, 0 to 10. Lowering it removes the highest-numbered Boxes first; drain them before applying."

  validation {
    condition     = var.box_count == floor(var.box_count) && var.box_count >= 0 && var.box_count <= 10
    error_message = "box_count must be an integer from 0 to 10."
  }
}
