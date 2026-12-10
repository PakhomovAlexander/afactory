- Implement Stage 4A durable linearizable `KeyValue<K, V>` and `EventLog<T>` Memory in
  `afl-engine` (`afl/store@20`), `afl-lang`, and `afl-ir`, including atomic `cas_put` with pre-CAS
  `E_idem` replay, deterministic `(join_barrier_epoch, canonical_frame_key, local_seq)` `EventLog`
  ordering, SHA-256 tenant scope keys, and conservative `E0407` verification across scopes.
