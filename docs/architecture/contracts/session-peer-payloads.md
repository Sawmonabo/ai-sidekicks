# Session tools across computers

The calling daemon checks the session tool grant and uses its existing connection to the owning computer. Only an authenticated machine of the same account may call these methods. Both computers must still have Remote Control enabled and their original key registrations. The owner checks the actual channel identity and rejects local and device callers with `machine.permissionDenied`. Tool calls never forward through another owner.

## Directory and conversation reads

The [machine methods](../../../crates/sidekicks-contracts/src/session/peer.rs) carry the same arguments and results as the local session tools.

- `session.peer.list` takes an optional exclusive `after` session id. It returns `sessions` ordered by local id, `more` for a following page and `incomplete` when some entries could not be verified. Each result carries the session line, real-name flag, archive state, optional group, and `target` containing the local session id and the provider conversation reference when known. Neither the native provider id nor its configuration path is a route.
- The caller replaces the line's id with an id scoped to its owning computer and certified key and uses the computer's signed name. A name shared across computers requires an explicit id. An incomplete lookup leaves exact ids available.
- `session.peer.read` takes that `target` and the checked `session_read` arguments with the owner's id. The owner rechecks the conversation and returns one bounded answer or a refusal. The owner also checks output, hit and continuation references on later pages. Only session records are available. No shell commands, input buffer or scrollback are accessible through this method.
- `session.peer.search` takes the checked `session_search` arguments and a page limit. A `related_to` search also carries the selected conversation's `target`. Each computer searches only its own index. The caller joins hits and reasons to that computer's verified directory rows. Continuations belong to that same computer and search.
- `session.peer.options` takes `{}` and returns one computer's available choices and count. The caller labels them with the verified computer name. Starting a session checks its destination and choices again.
- `session.peer.ask` takes an exact target and a question. The owner checks its directory again, asks the same read-only copy as a local caller and returns only the copy's answer. The calling computer owns the task and its notification. Losing the connection never repeats the question.
- `session.peer.wait` takes a target and an optional `continuation`. The owner selects the turn once. A `watch` response identifies the selected run or terminal turn for later calls on that owner. An `ended` response carries the usual session wait outcome.

## Starting and organizing sessions

- `session.peer.start` takes the source session id, original message id, permission level, optional copy target and named settings. The receiving computer checks its own projects, worktrees, providers and choices. A refusal gives its reason and, if the session already exists, its id in `created`. A creation result identifies the actual target, name, provider, model, project, optional copy source and `opening`. The opening records the chosen level and, where applicable, a checkout digest, branch and new tree id. The caller saves the creation result with the original request digest before preparing the first message. Creation alone does not deliver that message.
- `session.peer.update` changes one hosted session. Each link end must resolve to a selected conversation on that computer. Only related links can be removed.
- `session.peer.group` organizes hosted sessions in a single project on the receiving computer. The owner resolves every member before changing the group.

## Sending and following a message

A route pairs the original delivery id and source session id with the selected target. The authenticated computer supplies the scope of the source id. The owner's directory supplies the target and current writer. The sender name and permission level describe the incoming message. Neither grants access on the receiving computer.

- `session.peer.file.write` takes the route and a file's key, name, size and content hash. Omit `part` to open or resume the upload and read the saved byte count. Each part uses the receiver's stream id and the normal artifact chunk limits. No path crosses computers.
- `session.peer.send` takes that route, the sender name and mode, the provider's message chain, the message and ordered file descriptors. A first message also carries the opening for a fresh check before delivery. The owner rechecks the conversation and records the original id before handing anything to a provider. A repeat of the same call can read the first receipt. A different computer, conversation or message cannot reuse that id.
- `session.peer.receipt` takes the same route and an optional `after` state. With `after`, the call waits while that state remains current and open. The result is `missing` or `recorded`. A recorded receipt gives the current state and whether it is final. It can include a reason or the outcome of the exact turn the message opened. A delivered message that opened a live hosted turn identifies the message, run and turn number.
- `session.peer.stop` takes the source session id, target and optional `turn` from the original receipt. The calling computer captures eligible turns before looking up the recipient. The owner checks the sending computer, original sender, delivery, open run and turn again at intervention. Without a matching opening the owner can report why it stopped nothing.

The sender queues an addressed message while the receiving computer is offline. Its private routing index holds the original computer identities, delivery and call ids, request digest and transfer progress. Hosted message text stays in the session's ordinary tool event. A terminal caller keeps a pending envelope while the service runs. After a restart it needs the verified original provider call and matching arguments. If an attempted transfer loses its response, the sender asks for its receipt. Missing evidence after a possible handoff never authorizes a second send.
