# Commands

Every command the product ships: what a person types into the `sidekicks` command line, the modes the background service starts its own program in, and the program and link file names. The specs and plans named in each row say how a command behaves; this page is the one list of names.

## How a command is named

- A command a person types is a group word, then a verb: `sidekicks data export`, `sidekicks account login`. Two words are never joined with a dash into one command.
- A group word is a singular noun with an explicit `list` verb: `sidekicks device list`, `sidekicks crash list`.
- One act takes one verb everywhere: `login` and `logout` for every sign-in, `list` for every listing.
- A modifier of a command is a flag, never a command of its own: `sidekicks daemon update --check`.
- A program or link file keeps the `sidekicks-` prefix, which marks the file as the product's among other programs' files: `sidekicks-daemon`, `sidekicks-command-wrapper`. The prefix is part of a file name only, never of a command a person types.

## Commands a person types

| Command | What it does | Specified in |
| --- | --- | --- |
| `sidekicks account login` | Signs this computer in to the hosted account through the background service, opening the sign-in page in the browser. | [Spec-006](../specs/006-local-ipc-and-daemon-control.md), [Plan-015](../plans/015-hosted-account-and-identity.md) |
| `sidekicks account logout` | Signs this computer out of the hosted account through the background service. | [Spec-006](../specs/006-local-ipc-and-daemon-control.md), [Plan-015](../plans/015-hosted-account-and-identity.md) |
| `sidekicks account delete` | Asks before permanently deleting the hosted account and signing this computer out. Local data stays. Use `--yes` to skip the prompt. A change of account or relay stops the deletion. | [Spec-020](../specs/020-data-retention-export-and-deletion.md) |
| `sidekicks account show [--json]` | Reads your current name and id from the hosted account. If you are signing in or signed out, the text command shows that state. JSON requires a signed-in account. | [Spec-016](../specs/016-hosted-account-and-identity.md), [Plan-015](../plans/015-hosted-account-and-identity.md) |
| `sidekicks account rename <name> [--json]` | Changes your hosted display name. Quote names containing spaces. Past activity and provider accounts stay unchanged. JSON returns the update time. | [Spec-016](../specs/016-hosted-account-and-identity.md), [Plan-015](../plans/015-hosted-account-and-identity.md) |
| `sidekicks data export <folder>` | Writes everything this computer keeps to a folder, as Settings' `Export all data` does. | [Spec-020](../specs/020-data-retention-export-and-deletion.md) |
| `sidekicks data erase` | Erases all local data, as Settings' `Erase all data` does; refused while the service runs; asks first, and `--yes` skips the question. | [Spec-020](../specs/020-data-retention-export-and-deletion.md) |
| `sidekicks data restore <backup>` | Restores a backup with the service stopped, for a computer with no app; asks first, and `--yes` skips the question. | [Spec-013](../specs/013-persistence-and-recovery.md) |
| `sidekicks daemon install` | Sets up and starts the background service. On Linux this enables the systemd user service and lingering so it runs after logout. Installation fails if the account cannot enable lingering. On macOS and Windows, add `--while-signed-out` to keep it running after logout. `--daemon-path <path>` registers another build of the service's program in place of the one beside the command line, and `--timeout <ms>` sets how long it waits for the service to answer (10,000 ms unless given). | [Spec-006](../specs/006-local-ipc-and-daemon-control.md) |
| `sidekicks daemon uninstall` · `start` · `stop` · `restart` · `status` | Removes, starts, stops, restarts or reports the background service. `stop` and `restart` ask first, and `--yes` skips the question. `start` and `restart` take `--daemon-path <path>` and `--timeout <ms>` as `install` does. If the service already answers, `start` leaves it running and ignores `--daemon-path`. A registered service can refuse a different program. On Linux, run `install` to change the registered program or re-enable a disabled user service. | [Spec-006](../specs/006-local-ipc-and-daemon-control.md) |
| `sidekicks daemon update [--check]` | Updates a standalone service after current work finishes or names the package manager’s command. Press Ctrl-C to cancel while waiting. If the new service fails to start, the command tries to restore and restart the previous service. On a Mac where the app owns the service, stages the same app and service update as Settings › General and prints `Update 0.9.4 is ready. Restart the app to finish.` with the version found. `--check` only reports availability and exits `0` when current, `100` when available or `1` when unable to check, including a caught panic. A panic without `--check` exits `70`. | [Spec-023](../specs/023-self-host-secure-defaults.md), [Plan-005](../plans/005-local-ipc-and-daemon-control.md) |
| `sidekicks device list [--json]` | Lists the account's computers and devices with their IDs. A dated reading shows when each connection was last confirmed. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks device link [--json]` | Shows the one-time link and QR code in an interactive terminal. Compare the six digits on both screens before answering yes. Only the final result goes to standard output. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks device rename <name-or-id> <new-name> [--json]` | Renames a computer or linked device. Quote names containing spaces. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks device revoke <name-or-id> [--yes] [--json]` | Revokes a linked device on all computers. Asks first unless given `--yes`. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks device forget <name-or-id> [--json]` | Removes a revoked device from the list. Its key stays revoked. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks device reach on` · `reach off` · `reach <computer> off` | Turn Remote Control on or off here, starting the service if needed. To turn it off elsewhere, name the computer before `off`, as in `sidekicks device reach Studio Mac off`. Each accepts `--json`. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks relay reconnect [--json]` | Asks the running service to take back the relay connection here after another copy displaced this computer. This can disconnect the other copy. Remote Control must already be on. | [Spec-027](../specs/027-remote-control.md) |
| `sidekicks relay repin --force [--json]` | After a deliberate key change, check the new key's SHA-256 SPKI hash on the server. Paste the 64 lowercase hex digits at the prompt or pipe one line to standard input. The running service keeps the existing pin if the hash does not match. | [Spec-022](../specs/022-first-run.md), [Spec-027](../specs/027-remote-control.md) |
| `sidekicks session list` · `show <session-id>` | [Lists local sessions](#local-sessions) or shows one session, its live runs and transcript cursors. | [Plan-001](../plans/001-session-core.md) |
| `sidekicks session create <file>` · `send <file>` | Creates a session or queues a message from a [JSON request](#local-sessions). Use `-` for piped input. | [Session requests](../architecture/contracts/session-payloads.md), [Queue requests](../architecture/contracts/run-control-payloads.md) |
| `sidekicks session watch <session-id> [--after <cursor>]` | [Follows session events](#local-sessions) from the start or after a saved cursor. | [Session events](../architecture/contracts/session-payloads.md) |
| `sidekicks agent list` | Lists saved agents with their IDs, scope, origin, WSL distribution where applicable, default provider, model and load problems. | [Plan-024](../plans/024-agent-definitions-and-peer-invocation.md) |
| `sidekicks agent create <file>` · `edit <file>` | [Creates or edits a saved agent](#saved-agent-requests) from a JSON request. Use `-` to read standard input. | [Plan-024](../plans/024-agent-definitions-and-peer-invocation.md) |
| `sidekicks agent delete <definition-id>` | Deletes one saved agent, including its provider file when applicable. Asks first. Use `--yes` to skip the question or delete from a script. The service still checks the selected version, file and orphan status. | [Spec-026](../specs/026-agent-definitions-and-peer-invocation.md) |
| `sidekicks workflow list` · `show` · `export` · `import` | Lists, shows, exports and imports workflow definitions, the same operations as the builder. | [Plan-014](../plans/014-workflow-authoring-and-execution.md) |
| `sidekicks workflow start` · `status` · `cancel` · `resume` | Starts a workflow run, reads it, cancels it or resumes it. | [Plan-014](../plans/014-workflow-authoring-and-execution.md) |
| `sidekicks mcp list [--refresh]` · `watch` | [Lists MCP servers](#mcp-servers) or follows live changes. | [Plan-022](../plans/022-mcp-server-configuration-and-governance.md) |
| `sidekicks mcp login <server-binding-id>` | Prints a private [sign-in link](#mcp-servers) and waits for confirmation. | [Plan-022](../plans/022-mcp-server-configuration-and-governance.md) |
| `sidekicks mcp add <file>` · `remove <file>` · `override <file>` | Adds, updates or removes a server, switches it on or off, or changes tool settings from a [JSON request](#mcp-servers). | [Plan-022](../plans/022-mcp-server-configuration-and-governance.md) |
| `sidekicks provider account list` · `register` · `correct` · `remove` · `switch` · `probe` | Lists, registers, corrects and removes Claude Code and Codex accounts; `switch` makes one the provider's current account; `probe` checks one. | [Plan-023](../plans/023-provider-accounts-and-credential-homes.md) |
| `sidekicks provider account login` · `code` · `cancel` | Starts an account's sign-in, hands in the sign-in page's code, or cancels a sign-in under way. | [Plan-023](../plans/023-provider-accounts-and-credential-homes.md) |
| `sidekicks provider account observe on\|off` | Turns Keep accounts fresh on or off for all eligible accounts on this computer. | [Plan-023](../plans/023-provider-accounts-and-credential-homes.md) |
| `sidekicks provider account quota` · `spend` | Shows an account's quota per limit, and its spend with the total across accounts. | [Plan-023](../plans/023-provider-accounts-and-credential-homes.md) |
| `sidekicks crash list` | Lists the crash reports this computer keeps. | [Spec-021](../specs/021-desktop-app-and-renderer.md) |
| `sidekicks open <address>` | Hands a `sidekicks://` address to the desktop app, as following the link does. | [Spec-021](../specs/021-desktop-app-and-renderer.md) |
| `sidekicks help [command]` | Prints the help for the command line or for one command. | [Plan-005](../plans/005-local-ipc-and-daemon-control.md) |

### Standalone service updates

A standalone distribution sets `SIDEKICKS_SERVICE_MANIFEST_URL` to its HTTPS release
manifest on GitHub Releases and `SIDEKICKS_SERVICE_VERSION` to the positive release
number shipped with the command line. Both values are fixed at build time. Without
them the command reports that it cannot check for a release.

The command checks the service beside it against the release for this computer.
It rejects older releases and verifies the download’s SHA-256 before asking the
service to restart. An update keeps the release numbers and checksums beside the
program so the next check can identify the installed version even after a rollback.

A Windows update also requires the matching Linux runtime archives in the same
manifest. For example, `win32-x64` uses `linux-x64-glibc` and `linux-x64-musl`.
For arm64, use `win32-arm64`, `linux-arm64-glibc` and `linux-arm64-musl`. The
command verifies both downloads before stopping the service. Each distribution
uses the archive for its C library at its next start, even when offline. Rolling
the service back also selects its previous archives. Checking for an update or
installing it never starts a distribution.

### Local sessions

Run `sidekicks session list` to find the session ID, then `sidekicks session show <session-id>`
to see live runs and the earliest and latest transcript cursors. Every session command accepts
`--json`. The list includes the full opening snapshot (`sessions` and `chatCount`). Keep the
output private. It can include message previews, unsent drafts and session events.

Use a private JSON file or pipe a single request to `-`. The CLI reads the file where you run
the command, including in WSL. Replace the placeholders below and generate a different UUID
for each new request. If the reply is lost, check the session list or events first. To recover
an unconfirmed result, repeat the original request with the same key. The CLI never resends
a session request automatically.

For a chat, choose an available provider and model. Save this
[session.create request](../architecture/contracts/session-payloads.md) as `chat.json`
and run `sidekicks session create chat.json`.

```json
{
  "clientIdempotencyKey": "<fresh-uuid>",
  "binding": { "kind": "chat" },
  "lead": { "providerName": "<provider>", "modelId": "<model>", "effort": null }
}
```

Copy the returned session ID into an
[agent.queueItem.create request](../architecture/contracts/run-control-payloads.md).
Save it as `message.json` and run `sidekicks session send message.json`.

```json
{
  "sessionId": "<session-id>",
  "clientIdempotencyKey": "<another-fresh-uuid>",
  "content": "Explain the latest changes."
}
```

The receipt gives the queue item ID and state. For a queued or admitted item, the command
exits 0 without waiting for a reply. A previous send can also return as undelivered (75),
handed back, canceled or superseded (78). Check the receipt before sending another message.

Run `sidekicks session watch <session-id>` for past and new events. Add `--after <cursor>`
to resume after the last event received. Use `transcriptCursors.latest` from `show --json`
to follow changes from that reading onward. With `--json`, watch writes one frame per line.
Each `blockStarts` array contains bytes. Read each group of four bytes as a little-endian
unsigned integer to get a Markdown block's offset in UTF-16 code units from the start of
the row's text after removing terminal escape sequences.
Save the last `changes[].cursor` for that session, keeping it across an empty `caughtUp`
frame. A `behind` frame signals a gap and ends the watch with exit 75. Read the session
again before resuming at its latest cursor. Ctrl-C stops the command and leaves the session
running.

### MCP servers

Run `sidekicks mcp list` for the service's latest readings or add `--refresh` to probe first.
Check any sources it could not read. Use `--json` for the complete response, including
the binding fields, tool names and settings. Start `sidekicks mcp watch` to follow changes
as they happen. It writes one notice per line with `--json`. Press Ctrl-C to stop. If the
connection drops, start the watch again and read the list to catch up.

To sign in, copy the server's `serverBindingId` from `sidekicks mcp list --json` and run
`sidekicks mcp login <server-binding-id>`. Open the link it prints and keep it private.
The command writes the link once to standard output, then waits for the service to confirm
the result. With `--json`, the link (`authorizationUrl`) and result appear on separate lines.
A confirmed result has an `outcome` of `success` or `failure`. A missing entry gives
`"reason": "notListed"`. If the service returns a saved acknowledgment without a link or
a completion, the command reports `"reason": "unconfirmed"`.
Ctrl-C stops waiting. Running the command again starts a new sign-in.

For a change, supply a private JSON file or use `-` with piped input. Keep credentials out
of command arguments. Use the [request fields](../architecture/contracts/mcp-governance-payloads.md)
for the selected operation. Include `provider`, `serverName`, `scope` and a fresh UUID in
`clientIdempotencyKey`. If a reply is lost, retry only the identical request with the same key.
The CLI never repeats a change automatically.

For example, `sidekicks mcp add server.json` adds or updates a server. Replace the example
address with your server's address. For each distinct change, generate a new UUID and
substitute it for `<fresh-uuid>` in `server.json`.

```json
{
  "provider": "codex",
  "serverName": "docs",
  "scope": "user",
  "clientIdempotencyKey": "<fresh-uuid>",
  "config": { "transport": "http", "url": "https://example.org/mcp" }
}
```

- `add` and `remove` accept `user`, `project` and `local`. For a project or local server,
  include its root in `scopeRef`. Keep WSL paths in Linux form with `place` set to
  `{"distro":"Ubuntu"}` for a distribution named Ubuntu. Copy these fields exactly when editing.
- `add` uses `mcp.server.upsert`. For a program, set `config.transport` to `stdio` and provide
  `config.command`. Set the top-level `hasSecretArgs` to `true` if any supplied `config.args`
  must stay hidden. Unmarked arguments can appear in results. On edits, use `keepEnv` or
  `keepHeaders` to retain named values in a replacement map, or `keepUrl` for a hidden address.
- `remove` takes just the binding fields and key. It removes the server's tool approval rules
  and signs out the address when no other binding uses it. It asks first. Use `--yes` to skip
  confirmation or when piping the request.
- `override` also accepts plugin, connector and managed servers. Copy any `scopeRef` from
  the list. Include `"override": {"toolName": "search", "enabled": false}` to disable a tool.
  With `--clear`, supply `toolName` and one `facet` instead of `override`. Choose `enabled`,
  `approvalMode` or `idempotencyClass`.
- `override --server` takes `enabled` at the top level to switch the whole server. Only a
  connector or managed server requires `projectRoot` for the switch, with `place` for WSL.

A saved change can still fail to reach a live session. Check the result for session and
reload failures before deciding whether to restart a session.

### Provider accounts

Run `sidekicks provider account list` for account IDs. Add a provider ID to limit the list.
These commands use the running background service. Use `--json` for machine-readable results.
Sign-in instructions go to standard error. Keep the sign-in page address and device code private.

- To add an account, run `sidekicks provider account login --provider <provider>`. To sign in
  again, run `sidekicks provider account login <account-id>`. Use `--no-browser` to finish
  elsewhere. Leave the command running until the provider confirms the result.
- If the provider asks for a code from the sign-in page, run
  `sidekicks provider account code <attempt-id>` in another terminal. Enter the code when
  prompted. A device code goes on the provider's page instead. Ctrl-C in the login terminal
  or `sidekicks provider account cancel <attempt-id>` asks to stop that sign-in.
- To register before signing in, run
  `sidekicks provider account register <provider> --billing <mode>`. Choose `subscription`,
  `metered` or `unknown`. Add `--make-default` to request a switch.
- To register with a token or API key, add `--token --name <name>`. To replace a saved token,
  add `--token --replace <account-id>` instead. The token and the sign-in page's code are
  read from a hidden prompt or one line of standard input. Never put them in command arguments.
- `sidekicks provider account correct <account-id>` takes `--billing <mode>`, `--name <name>`
  or both. Only accounts named when supplying a token or API key can be renamed.
  `switch`, `probe` and `remove` each take an account ID. Removal asks first unless you pass
  `--yes`. It removes the local registration and its saved sign-in.
- `sidekicks provider account quota <account-id>` shows saved readings by limit and window.
  `sidekicks provider account spend <account-id>` shows committed spend for one account.
  Use `spend --provider <provider>` for each account and their combined total. Optional
  `--from` and `--to` take RFC 3339 timestamps with offsets. The start is inclusive and
  the end exclusive. Add `--group-by day` or `--group-by model` for a breakdown.

### Workspace status

`sidekicks daemon status` lists each workspace folder the service holds, including the
distribution name for a WSL folder. Shared folders appear once. `Workspaces  None` means
there are no workspace folders. `Workspaces  Unavailable` means the service could not
read them. Both the text and `--json` report how many more folders did not fit in the
reply. In JSON, `workspaces` contains `folders` and `omittedCount`, or is `null` when
unavailable. The data folder is separate.

## Saved agent requests

Each `sidekicks agent` command accepts `--json` to print the full service reply. For example,
`sidekicks agent list --json` includes instructions, hooks and account bindings. Keep that
output private. Prompts and errors go to stderr. Requests must use JSON objects with unique
keys. Speed and session options belong to a run and cannot be saved on the agent.

`create` reads a JSON object with a name and default binding. Choose a provider and model
available on this computer. This example follows the current account and default effort.
Save it as `reviewer.json` and run `sidekicks agent create reviewer.json`.

```json
{
  "name": "reviewer",
  "bindings": {
    "default": {
      "providerName": "codex",
      "modelId": "gpt-5.1",
      "providerAccountId": null,
      "effort": null
    }
  },
  "instructions": "Review the proposed change."
}
```

For a single project, include `"scope": "project"` and its `projectId`. Otherwise the agent
is available across projects.

`sidekicks agent edit <file>` reads a [partial update](../architecture/contracts/agent-definition-payloads.md).
Start with these four required fields from the original entry in `sidekicks agent list --json`.

| From the selected entry | In the edit request |
| --- | --- |
| `definitionId` | `definitionId` |
| `updatedAt` | `expectedUpdatedAt` |
| `orphaned` | `expectedOrphaned` |
| `sourcePath` | `expectedSourcePath` |

Keep the source path exactly as listed, even in WSL. Add only the fields to change.
If the entry changes, review the new version before preparing another edit.

For example, `"toolAllowlist": []` disables all tools. Set it to `null` to restore provider
defaults or leave it out to keep the current setting. Supplying `bindings` or `hooks`
replaces that whole field. To reattach an orphaned agent, include `reattachFilePath` with
the new file's path in the invoking terminal. Only this new path is translated.

## What the command line prints

Each act prints one line naming the act and the background service. A question is its sentence, then `[y/N]`; `y` or `yes` in any case is a yes, and `--yes` answers it beforehand.

| Command | Lines |
| --- | --- |
| `daemon start` | `Started the background service.` · `The background service is already running.` · on Linux, where the service cannot leave the login's scope: `Started the background service. It stops when you log out: <cause>.` · the service that runs while the person is logged out, started without `sudo` (exit 77): `The background service runs while you are logged out. Start it with sudo sidekicks daemon start.` · launchd not running it in time under `sudo` (exit 69): `The background service did not start running within <ms> ms of its start` |
| `daemon stop` | the question `Stop the background service? Work in flight stops, and nothing new starts until it is running again.`, with how many sessions typed in a terminal will disconnect, or `Couldn't count the sessions typed in a terminal. Any there will disconnect.` · `Stopped the background service.` · `The background service is not running.` · a stop that did not happen (exit 75): `Couldn't stop · the background service is still <step>`, the step in its own words, while a step of the stop is still running, or `Couldn't stop · the background service couldn't save that you stopped it, so it may resume your sessions when it starts` |
| `daemon restart` | the question `Restart the background service? Work in flight continues once it is back.` · `Restarted the background service.` · on Linux, where the service cannot leave the login's scope: `Restarted the background service. It stops when you log out: <cause>.` · without `sudo` for the service that runs while the person is logged out (exit 77): `The background service runs while you are logged out. Restart it with sudo sidekicks daemon restart.` |
| `daemon start` · `restart` under `sudo` with `--daemon-path` (exit 78) | `The background service runs while you are logged out with its own program. Run the command again without --daemon-path.` |
| `daemon install` | On Linux, `Installed the background service. It runs even when you are signed out.` or `The background service is already installed. It runs even when you are signed out.` · `Installed the background service. It starts at login and is running now.` · over SSH with no one at the Mac's screen: `Installed the background service. It starts at your next login at this Mac.` · `The background service is already installed. It starts at login.` · `--while-signed-out` under `sudo`: `Installed the background service for this Mac. It runs while you are logged out.`, `The background service is already installed to run while you are logged out.`, or, with secrets still in the login keychain, `This Mac cannot keep the background service running while you are logged out: the sign-ins and secrets are in the login keychain. Log in at this Mac once, run the command there, then it runs while you are logged out.` · a plain install beside that service: `The background service is already installed to run while you are logged out. See it with sidekicks daemon status.` |
| `daemon uninstall` | `Removed the background service. Your data is kept.` · On Linux this leaves account lingering in place for other services. · where the app runs it: `The app runs the background service on this computer. Turn it off in System Settings › General › Login Items & Extensions.` · the service that runs while the person is logged out: `The background service no longer runs while you are logged out. It starts at login and is running now.` (with no one at the screen: `… It starts at your next login at this Mac.`), canceled: `The background service still runs while you are logged out: the administrator password was not given.`, refused by macOS: `The background service could not be fully removed: <macOS's message>. Check it with sidekicks daemon status.`, without `sudo` or a screen session: `The background service runs while you are logged out. Remove it with sudo sidekicks daemon uninstall.` |
| `daemon status` | On Linux, `The background service is installed but turned off.` for a disabled user service, or `The background service stops at logout. Run sidekicks daemon install to keep it running.` if lingering is off · `The background service is running and starts at login.` · `The background service is installed and starts at login, but is not running.` · `The background service is not installed.` · `The background service is installed but turned off in System Settings › General › Login Items & Extensions.` · `The background service is running and keeps running while you are logged out.` · `The background service is installed to keep running while you are logged out, but is not running.` · `The background service speaks protocol <the service's>; this command speaks <its own>. Update the one that is older.` · a stop that did not happen, the service not answering (exit 69): `Couldn't stop · the background service is still <step>`, the step in its own words, or `Couldn't stop · the background service couldn't save that you stopped it, so it may resume your sessions when it starts` |
| any command that starts the service, where the person turned the app's service off | `The app's background service is turned off. Turn it on in the app's Settings › Runtime.` |
| `data erase` | refused while the service runs: `Stop the background service first: sidekicks daemon stop. Then run sidekicks data erase again.` · `Erased everything this app keeps on this computer.` |
| `data restore` | refused while the service runs: `Stop the background service first: sidekicks daemon stop. Then run sidekicks data restore again.` · the question `Restore the backup from <date and time>? What this app keeps now is replaced by the backup's copy.`, the date and time from the backup's manifest · `Restored the backup. Start the background service with sidekicks daemon start.`; the service stays stopped, as after `data erase` |
| `data export` | `Exporting… 12 of 40 sessions.` then `Exported 40 sessions to <path>.` |
| `relay reconnect` | `Relay reconnection requested` or `{}` with `--json`. Check `sidekicks daemon status` to see whether it connected. |
| `relay repin --force` | `Relay key updated` or `{}` with `--json`. The prompt goes to standard error. |
| `open` | with no app to take the address: `No app on this computer opens sidekicks:// addresses. Install the AI Sidekicks app, then try again.` |

## Modes of the service's program

Nobody types these. One program, `sidekicks-daemon`, is signed and shipped; the service, a provider or git starts it in one of these modes as `sidekicks-daemon <mode> …`. Each mode is a hidden command, so the program's help lists none of them.

| Mode | Started by | What it does |
| --- | --- | --- |
| `hook provider --provider <id> --event <event>`, with `--hooks <session file>` for a helper's own commands | Codex, as a hook command | Reads the hook's input on standard input, asks the daemon's `provider.hook.call` for the driver of the provider `<id>`, the one whose driver composed the command, and prints the answer; exits 2 when the daemon stays away through the redial or the call fails. With `--hooks`, runs a Codex helper's own command hooks. On the terminal Codex service, it relays the daemon's two hooks to the service. |
| `hook git <hook name>` | git | The commit hook that stamps `Agent-Run`. |
| `system-service` | launchd, from the property list `sudo sidekicks daemon install --while-signed-out` writes | Runs the background service as the Mac's system service, which keeps running while the person is logged out. |
| `isolated-service <home>` | Integration tests and unpackaged desktop launches with `SIDEKICKS_ISOLATED_HOME` | Runs the service on a private endpoint under an existing absolute, owner-private home. Commands get system tools and private folders. The service stores secrets in a plain items file, skips the account's login environment and keychain, and loads no host providers. |
| `secrets move files` · `secrets move keychain` | Offline credential moves, including `sidekicks daemon uninstall` | Moves registered provider sign-ins and service secrets between the login keychain and the logged-out service's files. An interrupted move resumes in the recorded direction at startup. |
| `secrets move files register` | `sidekicks daemon install --while-signed-out` in the person's login session | Keeps the data folder locked while the installer registers the service. The installer confirms registration or asks the same process to undo its transfers. |
| `secrets check keychain` | `sidekicks daemon uninstall`, in the person's login session | Checks that the login keychain takes a value now, without holding the data folder, before secrets are moved back into it. |
| `wsl` | The service, through `wsl.exe` | The WSL server, one per WSL 2 distribution that has work. |
| `banners` | The service, in the person's Windows desktop session | Shows and withdraws Windows notifications while the service runs signed out. |
| `shell <daemon-pid>` | The service | Starts each terminal shell inside the service's process containment, reading the shell's program, arguments, folder, environment and any text the shell parses itself from its start confirmation. |
| `console <pid>` | The service, on Windows | Sends a shell the hard stop (`CTRL_BREAK_EVENT`) and checks whether a console is waiting. |
| `console input <pid>` | The service, on Windows | Writes how many input events wait unread on a shell's console, so the screen's answers stop while its program reads none of them. |
| `environment <marker>` | The person's login shell, which the service starts once at its start | Prints the environment the login shell hands it between two marker lines, each entry ended by a NUL, so the service reads the environment every provider starts from without any program of the system's. |
| `minidump` | The service | Writes the service's own crash reports. |
| `index` | The service | Rebuilds the session search index in a child process, so a crash there cannot take the service down. |
| `database shell` | The service | SQLite's own shell, used for `.recover` on a damaged database. |
| `database copy` | The service | Copies a damaged database aside in a child process, so the service's file locks survive. |
| `database backups [folder]` | The app | Lists the available backups in a chosen or configured folder. |
| `database restore select <backup>` | `sidekicks data restore` | Reads the backup for confirmation and identifies its source. |
| `database restore check <folder> <backup-id> <source>` | The app | Checks the selected backup before stopping the service. |
| `database restore apply <request-id> <backup> [<source>]` | `sidekicks data restore` | Restores the confirmed backup while the service is stopped. With `--yes`, the service program selects the source under the data folder lock. |
| `database restore apply <request-id> <folder> <backup-id> <source>` | The app | Restores the listed backup after checking the selection again under the data folder lock. |
| `database restore receipt <request-id>` | `sidekicks data restore` or the app | Settles an interrupted restore and reads its recorded result if the reply was lost. |
| `data erase` | `sidekicks data erase` | Erases everything the app keeps on this computer with the service stopped: signs every account home out through its provider's own sign-out before it deletes it, then ends what a stopped service left running, deletes the keychain items, then the data folder but its backups. |
| `ingest measure <file-bytes>`, `ingest draw <file-bytes>` | The service | Each child reads exactly that many PDF bytes on standard input. `measure` returns the page count and first page's size in points. `draw` returns the count followed by the first page's PNG. |

## Program and link files

| File | Run by | What it is |
| --- | --- | --- |
| `sidekicks` | The person | The command line. |
| `sidekicks-daemon` | The operating system, once `sidekicks daemon install` registers it | The background service and every mode above. |
| `sidekicks-wake-helper` | macOS or Linux | The administrator-approved helper schedules wakes through IOKit or [Linux system timers](../operations/local-daemon-runbook.md#optional-wakes-on-linux). |
| `socat` | Claude Code’s Linux sandbox and its network proxy | Relays network connections. |
| `bwrap` | Claude Code’s Linux sandbox | Creates isolated namespaces for a command. |
| `sidekicks-command-wrapper` | Claude Code (`CLAUDE_CODE_SHELL_PREFIX`), and Codex through the executor relay | A link to `sidekicks-daemon` that wraps each command an agent runs, so the service sees and controls it. |
| `sidekicks-command-askpass` | git and ssh inside an agent's command (`GIT_ASKPASS`, `SSH_ASKPASS`) | A link to `sidekicks-daemon` that brings git's and ssh's password questions to the person. |
| `sidekicks-git-askpass` | git, during a clone the service runs | A link to `sidekicks-daemon` that brings a clone's questions to the clone card. |

A link's file name picks its mode, whatever folder it runs from, so each link runs the same signed program. The links live in the `bin` folder of the service's data folder (`~/.ai-sidekicks/bin`), never beside the program, whose folder sits inside the signed app and may not be writable. The service makes each link there at its start, in development and in a release alike, where one is missing, cannot be opened or opens another build: a hard link, a symbolic link where the system refuses a hard link for any reason, and on Windows a copy where it refuses a symbolic link too. A link a crashed start left half made is removed first, and one that cannot be removed is logged and left. A missing link the service cannot make fails its start; one that opens another build or cannot be opened, and cannot be made again, such as a copy a running command still holds on Windows, is logged and kept until the next start.

On Linux the service keeps [verified sandbox programs](../../tools/sandbox/README.md) under
`tools/<program>/<version>/` in its data folder. It adds each installed program’s `current`
directory to the end of the Claude Code search path, so personal and system installations win.
When AppArmor restricts unprivileged user namespaces, the service leaves `bwrap` to the system.
