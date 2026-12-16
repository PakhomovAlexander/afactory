---
kind: fixed
---
Route `af-gateway` clock-probe subprocess reaps through `af_process::reap::output` and keep `every_child_reap_outside_af_process_is_locked` green across `af`, `af-extension`, and `af-gateway`.
