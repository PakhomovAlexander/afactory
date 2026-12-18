- Configured `.af/afl-pr-report/` public verification policy for the `#426` AFL GA run and
  added opt-in `publisher-mode = shared-maintainer` support to `scripts/check-afl-pr-report.py`
  so ordinary and `release/*` PRs opened by a shared maintainer account are not blocked while
  `af-publication/*` and AFL-claimed PRs remain strictly verified.
