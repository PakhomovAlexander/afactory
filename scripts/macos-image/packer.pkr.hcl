# Pre-baked macOS `macos-release` VM base image definition (Blocker B5).
# Compatible with Tart (Apple Virtualization.framework) and Orka OCI workflows.
# Every baked tool version and binary archive is pinned explicitly by version
# and SHA-256 digest; never reference floating tags or unpinned brew installs.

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

variable "rustup_version" {
  type        = string
  description = "Exact pinned rustup release version (e.g. 1.28.2)"
  validation {
    condition     = can(regex("^[0-9]+\\.[0-9]+\\.[0-9]+$", var.rustup_version))
    error_message = "rustup_version must pin an exact semver release."
  }
}

variable "rustup_init_sha256" {
  type        = string
  description = "Exact SHA-256 of rustup-init for aarch64-apple-darwin from static.rust-lang.org"
  validation {
    condition     = can(regex("^[0-9a-f]{64}$", var.rustup_init_sha256))
    error_message = "rustup_init_sha256 must be a 64-character lowercase hex SHA-256 digest."
  }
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
  validation {
    condition     = can(regex("^[0-9a-f]{64}$", var.nextest_sha256))
    error_message = "nextest_sha256 must be a 64-character lowercase hex SHA-256 digest."
  }
}

variable "sccache_version" {
  type        = string
  default     = "0.19.0"
  description = "Exact sccache version matching validate.yml"
  validation {
    condition     = can(regex("^[0-9]+\\.[0-9]+\\.[0-9]+$", var.sccache_version))
    error_message = "sccache_version must pin an exact semver release."
  }
}

variable "sccache_sha256" {
  type        = string
  description = "Exact SHA-256 of sccache-v<sccache_version>-aarch64-apple-darwin.tar.gz from mozilla/sccache releases"
  validation {
    condition     = can(regex("^[0-9a-f]{64}$", var.sccache_sha256))
    error_message = "sccache_sha256 must be a 64-character lowercase hex SHA-256 digest."
  }
}

variable "python_version" {
  type        = string
  description = "Exact pinned Python 3.13.x patch version for the official python.org macOS universal2 installer (e.g. 3.13.3)"
  validation {
    condition     = can(regex("^3\\.13\\.[0-9]+$", var.python_version))
    error_message = "python_version must pin an exact 3.13.x patch release."
  }
}

variable "python_pkg_sha256" {
  type        = string
  description = "Exact SHA-256 of python-<python_version>-macos11.pkg from python.org"
  validation {
    condition     = can(regex("^[0-9a-f]{64}$", var.python_pkg_sha256))
    error_message = "python_pkg_sha256 must be a 64-character lowercase hex SHA-256 digest."
  }
}

variable "minisign_version" {
  type        = string
  description = "Exact pinned minisign release version (e.g. 0.12)"
  validation {
    condition     = can(regex("^[0-9]+\\.[0-9]+(\\.[0-9]+)?$", var.minisign_version))
    error_message = "minisign_version must pin an exact release version."
  }
}

variable "minisign_sha256" {
  type        = string
  description = "Exact SHA-256 of minisign-<minisign_version>-macos.zip from jedisct1/minisign releases"
  validation {
    condition     = can(regex("^[0-9a-f]{64}$", var.minisign_sha256))
    error_message = "minisign_sha256 must be a 64-character lowercase hex SHA-256 digest."
  }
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
      "RUSTUP_VERSION=${var.rustup_version}",
      "RUSTUP_INIT_SHA256=${var.rustup_init_sha256}",
      "NEXTEST_VERSION=${var.nextest_version}",
      "NEXTEST_SHA256=${var.nextest_sha256}",
      "SCCACHE_VERSION=${var.sccache_version}",
      "SCCACHE_SHA256=${var.sccache_sha256}",
      "PYTHON_VERSION=${var.python_version}",
      "PYTHON_PKG_SHA256=${var.python_pkg_sha256}",
      "MINISIGN_VERSION=${var.minisign_version}",
      "MINISIGN_SHA256=${var.minisign_sha256}",
    ]
    script = "${path.root}/provision.sh"
  }

  post-processor "manifest" {
    output     = "macos-release-manifest.json"
    strip_path = true
    custom_data = {
      rust_toolchain     = var.rust_toolchain
      rustup_version     = var.rustup_version
      rustup_init_sha256 = var.rustup_init_sha256
      nextest_version    = var.nextest_version
      nextest_sha256    = var.nextest_sha256
      sccache_version   = var.sccache_version
      sccache_sha256    = var.sccache_sha256
      python_version    = var.python_version
      python_pkg_sha256 = var.python_pkg_sha256
      minisign_version  = var.minisign_version
      minisign_sha256   = var.minisign_sha256
      base_image        = var.base_image
    }
  }
}
