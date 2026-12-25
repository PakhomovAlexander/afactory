- Native Claude Code CLI provider adapter for AFL (`backend = "claude-subscription"`,
  `endpoint = "claude-cli"`, `[execution.claude_subscriptions.<alias>]`) for read-only roles and the
  bounded implementer role. It runs on the claude.ai login of a dedicated profile with every tool
  disabled, refuses a turn that another model, an API key or an MCP server took part in, and
  settles total input (cached included) and output tokens.
