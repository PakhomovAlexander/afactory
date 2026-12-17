---
kind: fixed
---
Prevent duplicate `opened` + `labeled` CI runs and cancelled-run macOS aggregator deadlocks on `--profile full` release PRs by creating full-profile release PRs as draft, attaching `release:full`, then marking ready (`ready_for_review`), skipping draft `release/*` runs in `ci.yml`, guarding `validate.yml` `lint`/`check` gates with `always() && !cancelled()`, and omitting `-E` from `minisign -S -s` fixture signing calls for minisign 2.x compatibility.
