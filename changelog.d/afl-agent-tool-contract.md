- AFL agent calls now start with zero tool permissions. Select `afl.tools/1` to declare
  versioned agent ceilings and explicit tool choices at each call. The compiler and compiled
  input verifier enforce the contract, and provider admission still governs dispatch.
