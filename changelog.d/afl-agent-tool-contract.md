- AFL agent calls now start with zero tool permissions. Select `afl.tools/1` to declare
  versioned agent ceilings and explicit tool choices at each call. The compiler and compiled
  input verifier enforce the contract, and provider admission still governs dispatch.
- Named workspace list, read, and search bindings can pin an exact relative path checked
  before opening it. New portable compilations use `afl/compilation@8` with `afl/ir@7`.
