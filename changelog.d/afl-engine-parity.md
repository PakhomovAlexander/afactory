- Union values, `Bytes` and `Size` inputs, `run.id`, authored `revise` reasons and `obligation` exit
  modes now work in real AFL runs as they do in check and simulation.
- `within` on workflow inputs matches URI prefixes and list subsets with the simulator's rules.
- Matching, comparing and allowlisting union and optional values, also from the policy file, give the
  same answer in a real run as in simulation, which now refuses the same `Identifier` inputs.
- Union, `Bytes`, `Size`, `Uri` and `Principal` inputs are checked alike in a real run and in simulation, and
  a malformed value is refused when the run starts instead of at the step that uses it.
- A restart compares inputs whose default depends on the run, and refuses when they would change.
- An AFL decision covers a union argument that its consumer takes as one member type.
- `af lang restart` checks steps that read `run.id`, accepts inputs whose default is a run principal
  without an execution declaration, and checks the copied steps in a dry run as in a real restart.
