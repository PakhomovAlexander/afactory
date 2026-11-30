- Plan identical Proxmox VMs with `af infra plan --count N`. Approval binds the whole reservation
  and its child operation IDs. Inspect child recovery, quota and per-VM release independently.
- Inspect authenticated v1 Proxmox trial receipts with their original approved values. Current
  reservations appear separately. An unverifiable historical receipt causes a journal error.
  Retained disks continue to reserve quota rounded up to GiB after verified shutdown.
