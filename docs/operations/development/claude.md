# Claude Code setup

## Worktree hooks

- `.claude/settings.json` wires the `WorktreeCreate` and `WorktreeRemove` hooks to `.claude/hooks/worktree.sh`, which creates worktrees under `.worktrees/` and refuses to remove an occupied one unless `WORKTREE_REMOVE_ALLOW_OCCUPIED=1` is set.

## Shell policy

- `.claude/hooks/bash-policy.py` is one script for two hook events, and it runs only where the untracked `.claude/settings.local.json` wires it to both, each with the matcher `Bash|Monitor` and the command `f="$CLAUDE_PROJECT_DIR/.claude/hooks/bash-policy.py"; if [ -f "$f" ]; then python3 -I "$f"; fi`. On `PreToolUse` it refuses the banned shell forms (`xargs`, `cd`, `pushd`, `rg -r`, `git stash`, a hook skip, a rewrite of pushed commits). On `PermissionRequest` it answers the removal prompt bypass mode still raises: a command with no `rm` or `rmdir` runs, an `rm` on spelled-out paths inside the checkout or Claude's temp folder runs, a trailing `/*` on such a folder included, and any other removal reaches the person. It reads `rm` and `rmdir` only, and logs each answer to `.claude/tmp/bash-policy.log`.

## TypeScript language service

- `.claude/marketplace/` is a plugin marketplace holding `typescript-native-lsp`, which runs the workspace's TypeScript 7 language server (`tsc --lsp --stdio`) for code intelligence; `.claude/settings.json` enables it in place of the official `typescript-lsp`, whose `typescript-language-server` needs a `tsserver.js` the TypeScript 6 compatibility package does not ship. `extraKnownMarketplaces` registers the marketplace by a path relative to the main checkout, so a worktree loads the same plugin, and it applies once the folder is trusted. The server starts only in a checkout with `pnpm install` run.
