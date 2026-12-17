---
kind: fixed
---
Omit `-E` when invoking `minisign -S -s <secret_key>` in release contract/harness tests (`minisign` 2.x only accepts `-E` with `-G` or with `-S`/`-R`/`-C` without `-s`).
