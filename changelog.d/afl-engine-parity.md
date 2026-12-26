- Union values, `Bytes` and `Size` inputs, `run.id`, authored `revise` reasons and `obligation` exit
  modes now work in real AFL runs as they do in check and simulation.
- `within` on workflow inputs matches URI prefixes and list subsets with the simulator's rules.
- Matching, comparing and allowlisting union and optional values, also from the policy file, give the
  same answer in a real run as in simulation, which now refuses the same `Identifier` inputs.
