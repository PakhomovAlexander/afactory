# Pre-baked macOS `macos-release` VM base image definition (Blocker B5).
# Compatible with Tart (Apple Virtualization.framework) and Orka OCI workflows.
# Every baked tool version is pinned explicitly; never reference floating tags.

packer {
  required_version = ">= 1.10.0"
  required_plugins {
    tart = {
      version = ">= 1.12.0"
      source  = "github.com/cirruslabs/tart"
    }
  }
}

variable "base_image" {
  type        = string
  description = "Immutable digest-pinned Tart macOS Sequoia/Sonoma base OCI image (ghcr.io/cirruslabs/macos-sequoia-xcode@sha256:...)"
  validation {
    condition     = can(regex("@sha256:[0-9a-f]{64}$", var.base_image))
    error_message = "base_image must be pinned by an immutable @sha256:<64-hex> digest."
  }
}

variable "image_name" {
  type        = string
  default     = "afactory-macos-release"
  description = "Local Tart VM image name produced by this build"
}

variable "rust_toolchain" {
  type        = string
  default     = "1.88.0"
  description = "Exact Rust toolchain channel matching rust-toolchain.toml"
}

variable "nextest_version" {
  type        = string
  default     = "0.9.132"
  description = "Exact cargo-nextest version matching scripts/install-nextest.sh"
}

variable "nextest_sha256" {
  type        = string
  default     = "6ce5c844ae3cdac3f6f42fd86bf71a8bf99aecd76bab9f6743c808223d31fad1"
  description = "Exact SHA-256 of cargo-nextest universal-apple-darwin archive matching scripts/install-nextest.sh"
}

variable "sccache_version" {
  type        = string
  default     = "0.19.0"
  description = "Exact sccache version matching validate.yml"
}

variable "python_version" {
  type        = string
  default     = "3.13"
  description = "Minor Python 3 version pre-installed for AF policy and gate scripts"
}

variable "vm_cpu" {
  type        = number
  default     = 6
  description = "vCPUs assigned to the macOS build VM during image baking"
}

variable "vm_memory_gb" {
  type        = number
  default     = 12
  description = "RAM (GiB) assigned to the macOS build VM during image baking"
}

variable "vm_disk_gb" {
  type        = number
  default     = 80
  description = "Disk size (GB) for the ephemeral macOS release VM image"
}

source "tart-cli" "macos_release" {
  from_ipsw    = ""
  vm_base_name = var.base_image
  vm_name      = var.image_name
  cpu_count    = var.vm_cpu
  memory_gb    = var.vm_memory_gb
  disk_size_gb = var.vm_disk_gb
  ssh_username = "admin"
  ssh_password = "admin"
  ssh_timeout  = "120s"
  headless     = true
}

build {
  name    = "macos-release"
  sources = ["source.tart-cli.macos_release"]

  provisioner "shell" {
    environment_vars = [
      "RUST_TOOLCHAIN=${var.rust_toolchain}",
      "NEXTEST_VERSION=${var.nextest_version}",
      "NEXTEST_SHA256=${var.nextest_sha256}",
      "SCCACHE_VERSION=${var.sccache_version}",
      "PYTHON_VERSION=${var.python_version}",
    ]
    script = "${path.root}/provision.sh"
  }

  post-processor "manifest" {
    output     = "macos-release-manifest.json"
    strip_path = true
    custom_data = {
      rust_toolchain  = var.rust_toolchain
      nextest_version = var.nextest_version
      sccache_version = var.sccache_version
      python_version  = var.python_version
      base_image      = var.base_image
    }
  }
}
