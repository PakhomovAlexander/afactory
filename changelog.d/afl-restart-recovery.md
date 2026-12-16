- AFL restart resumes recorded cutovers after interruption and reconciles admitted
  effect receipts before handing ownership to the target pin. Unknown outcomes
  keep the source fenced and are reported on retry. A missing source run returns
  exit code 3 with an `af/error@2` document under `--json`.
