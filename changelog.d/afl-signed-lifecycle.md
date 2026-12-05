- Add signed pins, requester challenges, structural run replay and signed
  decisions to `af lang`. The CLI checks current machine admission and revocations
  and uses the public `afl/store@20` format.
- Emit `afl/status@1` and `afl/decision@3` for signed lifecycle commands,
  including choice-specific preimages and durable cancellation after a signed denial.
- Admit the macOS dyld cache for confined AFL workers and overlay tools. Run overlay
  subprocesses through the bounded extension transport.
