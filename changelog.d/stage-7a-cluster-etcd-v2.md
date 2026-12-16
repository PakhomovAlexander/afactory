- Added the Stage 7A Cluster Etcd v2 slot coordinator (`afl_engine::cluster`) with fenced
  `/af/v2/runs/<id>/slots/<slot_id>` (`< 1 KiB`), `/af/v2/runs/<id>/header` (`<= 192 KiB`),
  window-anchored `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>` (`sub_receipts[] < 48 KiB`)
  with atomic `<= 64`-key `last_compacted_cursor` folding and deletion Txns, Etcd v3 MVCC
  compaction and headroom budget enforcement, depth-partitioned `0..=4` slot quotas, and a
  deterministic fault-injecting in-memory Etcd backend.
- Keep Stage 7A Etcd transaction guards and bitmap chunks wire-bounded as receipt and
  Merkle keys accumulate. Define the per-shard metadata allowance for receipt arrays smaller than 48 KiB
  and acquire fenced root slots for host-admitted AFL starts and resumes.
- Recover Stage 7A receipt windows using bounded Etcd key pages pinned to a single revision.
- Detect external writes that leave a newer live key with one Etcd range comparison.
- Encode Stage 7A sub-receipts below 48 KiB for batches of 256 shards with 128-byte shard
  IDs and up to three bytes of error code per shard. Apply the same allowance on write and replay.
- Register the Stage 7A batch receipt schema in the contract inventory and reject decoded
  sub-receipts that exceed the per-entry allowance.
- Let installed AFL root owners hand short clustered SQLite transactions to an independent
  local process, so takeover can proceed while the old owner is stopped. Bind completion
  replay to the owner fence and allocate concurrent EventLog sequences during projection.
