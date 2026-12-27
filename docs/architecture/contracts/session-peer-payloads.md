# Session tools across computers

The calling daemon checks the session tool grant and uses its existing connection to the owning computer. Only an authenticated machine of the same account may call these methods. Both computers must still have Remote Control enabled and their original key registrations. The owner checks the actual channel identity and rejects local and device callers with `machine.permissionDenied`. Tool calls never forward through another owner.

## Directory and conversation reads

The [machine methods](../../../crates/sidekicks-contracts/src/session/peer.rs) carry the same arguments and results as the local session tools.

- `session.peer.list` takes an optional exclusive `after` session id. It returns `sessions` ordered by local id, `more` for a following page and `incomplete` when some entries could not be verified. Each result carries the session line, real-name flag, archive state, optional group, and `target` containing the local session id and the provider conversation reference when known. Neither the native provider id nor its configuration path is a route.
- The caller replaces the line's id with an id scoped to its owning computer and certified key and uses the computer's signed name. A name shared across computers requires an explicit id. An incomplete lookup leaves exact ids available.
- `session.peer.read` takes that `target` and the checked `session_read` arguments with the owner's id. The owner rechecks the conversation and returns one bounded answer or a refusal. The owner also checks output, hit and continuation references on later pages. Only session records are available. No shell commands, input buffer or scrollback are accessible through this method.
