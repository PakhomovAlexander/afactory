- Use development harness preflight for the perf class in sealed Task gates and keep release
  validation bound to prepared release evidence.
- Report release-preflight comparison medians for the required feature count in the reviewed
  policy.
- Fetch the release commit's first parent in hosted class jobs so the selected perf preflight
  can verify the exact release paths from a shallow checkout.
