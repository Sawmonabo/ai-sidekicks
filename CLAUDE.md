@AGENTS.md

## Claude Code

Read the relevant sections linked from the shared instructions when their task begins. Keep specialist guides as ordinary links so they stay out of unrelated sessions. A nested `CLAUDE.md` and its imports load on demand. With a 200K context, keep each under 40,000 characters (`wc -m`). See [Claude Code memory](https://code.claude.com/docs/en/memory).

Only the designated dispatcher starts agents. The roles in `.claude/agents/` cover architecture, implementation, research, independent review and task coordination. Pass the actual request, phase and restrictions to each role. Keep the three internal plan-execution roles with that workflow. Invoke skills by name.

For worktree hooks, shell policy or TypeScript language tooling, read the applicable [Claude Code setup notes](docs/operations/development/claude.md).
