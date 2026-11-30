- Add opt-in Proxmox setup, allocation and release through a pinned management controller.
- Reserve release consent capacity for each allocation, verify observed footprints and hold
  disk admission until retained charges are known. Accept YAML setup manifests and expose
  lifecycle recovery in linked status and allocation views.
  Recover interrupted operations from a second client and inspect shutdown and retained disk
  evidence independently of cluster enrollment. Keep quota reserved when the broker reports
  `needs-review`, even if it reports that the VM is running.
- List the six public infrastructure lifecycle commands and their effects in `af help --json`.
- Describe every lifecycle argument in CLI help and the command catalog, including management
  credentials, exact plan IDs, GiB inputs and disk retention on release.
