# Remote Control Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-025 — Remote Control Bootstrap (control-plane HTTP routes)

The control plane's request-response operations are HTTP routes served from Cloudflare Workers by `axum` on `worker` per [ADR-013 Control Plane API](../../decisions/013-control-plane-api.md): one POST per procedure with a JSON body, a refusal answered `{code, category, message}`, and the control plane's own streams as Server-Sent Events. The control plane keeps no session record, so it serves no session route and no session event stream: a device reaches a session only through the machine that holds it, and that machine's service answers with its own `session.*` methods (session-payloads.md §Session Method-Name Registry).

The procedure types follow [API Payload Contracts §Procedure Types](./api-payload-contracts.md#procedure-types). Every procedure, event and error code takes its name from the one wire grammar in [Local IPC Payload Contracts §Wire-Name Grammar](./local-ipc-payloads.md#wire-name-grammar), `domain[.resource].action`, lowerCamelCase segments joined by dots with the action last, the same for Plan-025's control-plane HTTP procedures and Plan-005's JSON-RPC IPC methods, so a client's call sites read alike over local IPC and the control plane.

## Plan-025 — Machine Registration

The machine's first sign-in enrolls its key and records its initial name with Remote Control off. An explicit opt-in at that computer records permission on the account before the local switch turns on. At startup or reconnect, a signed-in service with its local switch on reads the account's permission before registering. An off decision made while the machine was offline still applies. Reachability comes from the relay connection. Registration creates no session events ([Plan-025](../../plans/025-remote-control.md)). The daemon serves `machine.settings.*` and `machine.folder.list` locally.

Method names follow [Local IPC Payload Contracts §Wire-Name Grammar](./local-ipc-payloads.md#wire-name-grammar), whose build-time check refuses an underscore in any segment.

### Machine Registration Method Registry

The machine's own record on the control plane: the daemon registers it, and the person renames or removes it from any linked device. Every call is decided against the caller's verified PASETO `sub`; a call that changes a row decides against that row as read in the transaction that writes it, and a caller who does not own the machine is refused `machine.permissionDenied`, the one refusal that never says whether the machine exists. The owning user is always the caller's verified identity and never a request member. The shapes are in `crates/sidekicks-contracts/src/machine/registration.rs`, and the statements rename and remove carry in `crates/sidekicks-contracts/src/trust_statement.rs`.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `machine.remoteControl.read` | `query` | `MachineRemoteControlReadRequest` | `MachineRemoteControlResponse` gives the enrolled computer's permission on the account, including while offline. |
| `machine.remoteControl.update` | `mutation` | `MachineRemoteControlUpdateRequest` | `MachineRemoteControlResponse` gives the stored permission. Any signed-in device on that account can turn it off. For another computer, the service supplies `enabled: false` and its selected `expectedHead`. A stale head returns `device.statement.refused`. This computer supplies `expectedHead: null`. This computer's own switch goes through `machine.settings.update`. Enabling requires the selected machine's own live token family, otherwise `machine.remoteControl.onlyAtThisComputer` (403). |
| `machine.statement.acknowledge` | `mutation` | `MachineStatementAcknowledgeRequest` with `statementHead` | `EmptyPayload` (`{}`). The credential selects the machine. It acknowledges a pending revocation only after verifying and committing that statement head locally. |
| `machine.register` | `mutation` | `MachineRegisterRequest` | `EmptyPayload` (`{}`). The selected machine's own live token family and current enrolled key are required. A different key returns `machine.keyChanged` (409). The transaction checks permission again and returns `machine.remoteControl.off` (409) if disabled. Registration refreshes only platform and service version. |
| `machine.rename` | `mutation` | `MachineRenameRequest` | `EmptyPayload` (`{}`) — control-plane route ONLY (Plan-025 Phase 3) |
| `machine.remove` | `mutation` | `MachineRemoveRequest` | `EmptyPayload` (`{}`) — control-plane route ONLY; the removal is the `machine.removed` statement it posts to the account's chain (Plan-025 Phase 5) |
| `machine.certificateChallenge.update` | `mutation` | `MachineCertificateChallengeUpdateRequest` | `EmptyPayload` (`{}`) — self-hosted relay ONLY, **daemon-called** while a shared-port certificate for the machine's wildcard name is being issued (Plan-025 Phase 8) |

```ts
// A request or reply that carries nothing: the method's whole effect is what it changed. Any member is
// refused.
type EmptyPayload = Record<string, never>; // {}

interface MachineRemoteControlReadRequest {
  machineId: MachineId;
}

interface MachineRemoteControlUpdateRequest {
  machineId: MachineId;
  enabled: boolean;
  expectedHead: TrustStatementHash | null;
}

interface MachineRemoteControlResponse {
  enabled: boolean;
}

interface MachineRegisterRequest {
  machineId: MachineId;
  identityKey: MachineIdentityKey; // the service's Ed25519 key, the one key a machine has: `{algorithm: "ed25519", publicKey}`, the public half in base64 (32 bytes); stored as machines.public_key and key_algorithm
  platform: string; // the operating system the service runs on, as the service reports it; at most 128 chars
  serviceVersion: string; // the service's version; at most 64 chars
}

// A rename, as the `machine.renamed` statement a trusted key signed:
// {kind: "machine.renamed", previousHash, issuedAt, signatures, machineId, name}.
interface MachineRenameRequest {
  statement: MachineRenamedStatement;
}

// A removal, as the `machine.removed` statement a trusted key signed:
// {kind: "machine.removed", previousHash, issuedAt, signatures, machineId}. The machine comes back
// only by being linked again, under new identity and channel keys and its same id.
interface MachineRemoveRequest {
  statement: MachineRemovedStatement;
}

// Only the enabled machine's own live sign-in may install its DNS-01 proof.
interface MachineCertificateChallengeUpdateRequest {
  machineId: MachineId;
  challengeValue: string; // the 43-character unpadded base64url SHA-256 digest
  machineSignature: string; // standard base64 of the Ed25519 signature over canonical {machineId, challengeValue}
}
```

The native relay verifies the signature against the current enrollment in the same account transaction as the update. The machine label is the lowercase hex encoding of the first 16 bytes of SHA-256 over the UTF-8 machine ID. The relay derives `_acme-challenge.<machine label>.<relay domain>` itself. One TXT value per machine stands for five minutes. Disabling Remote Control, replacing the machine key, removing the machine or restoring the database withdraws the proof.

### This Computer's Device List

The desktop and CLI follow `controlPlane.subscribe` with `{procedure: "device.subscribe", input: {}}`. After the subscription acknowledgment each `DeviceListReading` replaces the previous one. Its `type` is `live` with `list`, `held` with the last `list`, its `asOf` time and `reason` (`connecting`, `unreachable` or `notFollowing`), or `unread` with `reason` (`unreachable` or `signedOut`). The service shares the enabled machine's authenticated stream. Only a local caller can read it. Turning Remote Control off clears the list and closes subscriptions. While signed in with access off, an explicit read takes the first authenticated snapshot and closes the response. It returns `held` with `notFollowing` or an `unread` reason, then ends. It never registers the machine, keeps a list or retries. A device's `appVersion` is required and reads `null` until reported.

Each reading carries `displaced` for this signed-in computer's approved connection. It is true only while the relay holds this copy of its enrolled key for an explicit reconnect. It is independent of a device card's `seenInTwoPlaces`. The `live` and `held` readings also carry `keyReplacements`. Each entry is `{machineId, statement}` for another computer's latest active key if a passkey replaced its previous active key after this computer joined. The statement hash identifies that change across renames and reconnects. Removing a machine and enrolling it again starts a new link.

### Desktop machine selection

On its authenticated local connection the desktop opens `machine.connection.subscribe` with `{machineId, account, statementHead}`. The `AccountSelection` and verified head must match the current device list. The service checks the peer and shares one authenticated client for that machine under this sign-in. The subscription acknowledgment names the [local route](./local-ipc-payloads.md#selected-machine-requests).

Each `MachineConnectionState` replaces the preceding state. `connecting` includes reconnects. `connected` carries a fresh `generation` and the selected machine's `initializeResponse`, including any read-only version mismatch. `refused` carries a refusal `code` and ends the selection. On the same local connection, `machine.connection.reconnect` with `{subscriptionId}` wakes a pending retry and returns `{}`. It cannot restore a withdrawn permission. Closing the subscription or losing the local connection releases the selection and its streams.

Account and device actions, local host callbacks, notification settlement, connection and service lifecycle controls stay local. Only authenticated machine channels may carry internal `session.peer.*` methods. They are unavailable to desktop routing and web callers.

The local service follows `preview.portShare.subscribe` once for a selected machine, even while its views are in the background. Desktop readers share that list. The service replaces any received `localPort` with the localhost number it has reserved on this computer, starting at the shared port and advancing to the next free number on conflict. It omits `localPort` when it cannot listen, including on a read-only connection. Other hosts omit the field. Only the service opens `preview.portTunnel.*` calls for the desktop. Ending the last selection, removing the share or losing permission closes the corresponding listeners and forwards.

### Session transfers

The [session controls](../../specs/027-remote-control.md#interfaces-and-contracts) address the source daemon. Only authenticated machine peers can call the following methods. The Rust definitions in `crates/sidekicks-contracts/src/session/transfer.rs` and `transfer/blocks.rs` specify the payloads.

| Method under `session.transfer` | Effect |
| --- | --- |
| `destination` | Resolve local project, placement and account choices without accepting a peer-supplied filesystem path. |
| `prepare` | Reserve inert storage for an approved plan, destination session ID, ownership revision, inventory digest and byte count. |
| `inventory`, `gaps`, `send` | Register inventory pages, report missing or damaged ranges and supply the required blocks. |
| `verify`, `activate` | Check the staged workspace and history, then publish once when authorized. |
| `receipt`, `discard` | Read the durable phase or withdraw an unactivated reservation. A missing reply leaves the outcome unresolved. |

### Local device actions

`controlPlane.call` uses the signed-in account on this computer. The service supplies the DPoP proof for each request. Only a local caller can select one of these actions. No signing key or account token reaches the window or CLI.

| Procedure | Local input | Local result and effect |
| --- | --- | --- |
| `device.link.start` | `{}` | `StartedLink` holds `pairingId`, the local `expiresAt` and the link URL for display. |
| `device.link.read` | `{pairingId}` | `LinkComparison` has `type: "waiting"` after a bounded wait or `type: "ready"` with `name`, `platform` and six ASCII `digits` after verification. |
| `device.link.confirm` | `{pairingId, digits}` | `{}` after signing and submitting exactly the displayed proposal. |
| `device.link.cancel` | `{pairingId}` | `{}`. The service drops its proof even if the relay cannot be reached. |
| `device.rename`, `machine.rename` | `{deviceId, statementHead, name}` or `{machineId, statementHead, name}` | `{}` after signing and submitting the rename. |
| `device.revoke`, `machine.remove` | `{deviceId, statementHead}` or `{machineId, statementHead}` | `{}` after signing and submitting the revocation or removal. The service sends an accepted device revocation to each connected machine. |
| `device.forget` | `{deviceId, statementHead}` | `{}` after removing the revoked card. |
| `machine.remoteControl.update` | `{machineId, statementHead}` | `MachineRemoteControlResponse` for turning off another computer. This computer's switch goes through `machine.settings.update`. |
| `device.statement.list`, `device.pushAddress.update` | Hosted request | Hosted result. |

The selected head comes from the displayed list. A stale selection, a broken signed change or an attempt to forget an active device returns `device.statement.refused`. The service verifies and commits accepted statements against its retained account history. After a lost reply it obtains the signed continuation without resending the change.

### Device, Statement Chain And Push Method Registry

The control-plane procedures that keep the person's devices, passkeys and trust chain, and deliver a sealed push. A device calls them directly; the desktop app follows `device.subscribe` through the service's `controlPlane.subscribe` and uses `controlPlane.call` for the [listed procedures only](./api-payload-contracts.md#controlplane). Signed-in calls use the verified PASETO `sub` and require a current enrollment. A new device redeems and claims with its own DPoP key. The owning user is never a request member. The members are the ones [Spec-027 §Interfaces And Contracts](../../specs/027-remote-control.md#interfaces-and-contracts) states; the `device.*` shapes are in `crates/sidekicks-contracts/src/device.rs` and `device.push.send`'s in `crates/sidekicks-contracts/src/push.rs`, each landing with the unit that builds it.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `device.subscribe` | `subscription` | `EmptyPayload` (`{}`) | `DeviceListSnapshot`, then `DeviceListEvent` (stream). Each snapshot includes `machines`, `devices`, `passkeys`, the signed-in `account` (`userId` and `displayName`) and its WebAuthn `userHandle` for credential signals and `statementHead` (the newest statement hash or `null` before the chain opens). Each machine reports account permission (`remoteControl`) separately from its relay presence (`reachable`). Each device reports its signer (`linkedBy`) and the linking device’s signed name at revocation (`revokedLinker`, otherwise `null`). Forget removes only the revoked card. The warning on each device it linked follows the key that signed the link, even if another key later uses the same device ID. Statement events carry the statement kind as their name. Row events include `device.forgotten` and `machine.registered`. Each change, including a permission or account name change alone, delivers a whole replacement snapshot in the same shape as the first. The stream uses keepalives and ends on token expiry or family revocation per [ADR-013](../../decisions/013-control-plane-api.md) (Plan-025 Phase 5). |
| `device.link.start` | `mutation` | `EmptyPayload` (`{}`) | `DeviceLinkStartResponse` — opens the five-minute single-use link (Plan-025 Phase 5) |
| `device.link.redeem` | `mutation` | `DeviceLinkRedeemRequest` | `DeviceLinkRedeemResponse` — the new device redeems the link; both devices then show the six digits derived from their keys (Plan-025 Phase 5) |
| `device.link.read` | `query` | `DeviceLinkReadRequest` `{pairingId}` | The initiating sign-in receives `DeviceLinkPending` with state `waiting` or `redeemed`. A redeemed link includes the proposal, proof key thumbprint, machine keys and statement head. |
| `device.link.confirm` | `mutation` | `DeviceLinkConfirmRequest` `{pairingId, statement}` | `{}` after committing the exact `device.linked` or `machine.added` statement. |
| `device.link.claim` | `mutation` | `DeviceLinkClaimRequest` `{pairingId}` | The redeeming proof key receives `DeviceLinkClaimResponse` with state `waiting` or `linked`. The latter includes the signed statement to verify and the bound grant. |
| `device.link.cancel` | `mutation` | `DeviceLinkCancelRequest` | `EmptyPayload` (`{}`) (Plan-025 Phase 5) |
| `device.rename` | `mutation` | `DeviceRenameRequest` | `EmptyPayload` (`{}`) — posts the `device.renamed` statement (Plan-025 Phase 5) |
| `device.revoke` | `mutation` | `DeviceRevokeRequest` | `EmptyPayload` (`{}`) — posts the `device.revoked` statement (Plan-025 Phase 5) |
| `device.forget` | `mutation` | `DeviceForgetRequest` `{deviceId, statementHead}` | `EmptyPayload` (`{}`) — removes a revoked device's row; its `device.revoked` stays in the chain (Plan-025 Phase 5) |
| `device.statement.list` | `query` | `DeviceStatementListRequest` `{after}` | `DeviceStatementListResponse` — the caller's account's statements after `after` in chain order, from the chain's opening when `after` is `null`; an `after` that is no statement of the account's chain is refused `device.statement.notFound` (404); served to a signed-in caller by `crates/sidekicks-control-plane/src/account/statement_chain.rs` (`list_statements`), not counted against a rate limit (Plan-025 Phase 2) |
| `device.pushKey.read` | `query` | `EmptyPayload` | `DevicePushKeyReadResponse` `{applicationServerKey}` — the uncompressed P-256 VAPID public point in unpadded base64url for a linked browser subscribing to Web Push |
| `device.pushAddress.update` | `mutation` | `DevicePushAddressUpdateRequest` `{platform: "apns" \| "webPush", address}` | `EmptyPayload` (`{}`) — the signed-in device replaces its own address. Revocation and permanent provider expiration clear that registration. |
| `device.push.send` | `mutation` | `DevicePushSendRequest` | `EmptyPayload` (`{}`) — an enabled machine submits one [sealed notice](./attention-payloads.md#sealed-push-notice) for a linked device on its own account. The control plane sends it once with the operator's APNs or VAPID credentials, without storing it. |

**The link proof.** The initiating client appends `/#/link/<pairingId>/<secret>` to the HTTPS account origin. Both parts in the fragment are unpadded base64url. The fresh 32-byte secret stays on the two clients. Expired or used links return `device.link.expired` (410). The proposal binds the pairing, recipient, host kind, identity and channel keys, name, platform and app version. Its `mac` is HMAC-SHA256 under the link secret over the RFC 8785 bytes of `{proposal, proofKeyThumbprint}`, omitting `mac` from `proposal`. The original client verifies this proof against the actual redeeming key thumbprint and checks the machine keys against the signed chain. The displayed digits never travel to the issuer.

**The six linking digits.** After `device.link.redeem`, both devices compute the six digits from the link's secret, both devices' keys and the list of machine keys: HKDF-SHA256, the secret as input key, an empty salt, the RFC 8785 bytes of `{linkingKey, newKey, machineKeys}` (keys base64url, `machineKeys` sorted by raw key bytes) as info, the first 4 output bytes big-endian mod 10^6, zero-padded to six. One fixed test vector (the secret, both devices' keys, the machine keys and the expected six digits), committed with the code that computes the digits, is checked by the service and by the phone.

```ts
// One sealed push. The machine seals every notice to the device's own push key before it leaves, so
// the control plane and the push services carry bytes they cannot open.
interface DevicePushSendRequest {
  deviceId: DeviceId;
  delivery: "apnsAlert" | "apnsWithdrawal" | "webPush";
  sealed: string; // standard base64. The complete provider payload must fit in 4096 bytes.
  // Derived from the moment's stable id, so a later notice for the same moment replaces the earlier
  // one in place; 1 to 32 base64url characters, Web Push's `Topic` limit.
  collapseId: string;
  urgency: "high" | "normal"; // `Waiting on you` and a workflow's Notify step go at `high`; `Finished` and `Failed` at `normal`
  expiresAt: string; // ISO-8601 with offset; 24 hours after the moment
}
```

Web Push sends the decoded RFC 8291 body with `aes128gcm`. APNs receives `{aps, sealed}` with a mutable fallback alert or a background-only withdrawal. Each replacement uses the same collapse id. The issuer refuses expired notices, a mismatched platform or an unavailable push service with `device.push.refused`. It never follows a redirect.

### Terminal Control Method Registry

The shared-terminal write lease ([Spec-002 §Required Behavior](../../specs/002-machine-registration.md#required-behavior)) has one method, `terminal.control.take`. A **second method sits in the second table row and is not a lease operation at all** — `terminal.flowControl.update`, the renderer's back-pressure signal, registered and specified in its own block after the lease shapes below; it is grouped here because it addresses the same shell surface and takes the same transport posture, and it is called out as separate because it gates no bytes, holds no lease and adjudicates nothing. The lease method is **daemon JSON-RPC ONLY** — deliberately NOT the dual-transport shape of the machine registration mutations above: for those, the control-plane callee is itself the record authority, whereas the lease authority is the terminal-owning daemon, so a control-plane route would place the mutation on a party that can neither adjudicate nor enforce it. A Remote Control device calls the same method over its end-to-end channel to the machine, and the relay carries it as ciphertext it cannot read, so every take is adjudicated where the lease lives. **The machine is the only lease authority, and the control plane keeps no copy of the lease.** Every client — the machine's own windows and every Remote Control device alike — reads the holder by folding the daemon's `terminal.control.changed` broadcasts with the holder each shell's `terminal.subscribe` entry and the scrollback frame opening its output name; the daemon broadcasts every take and the auto-releases (disconnect, a closed pane, and an agent run's command ending or the run leaving `running` — [Spec-002 §Required Behavior](../../specs/002-machine-registration.md#required-behavior)). No control-plane table, roster member or projection-sync call carries a holder, so nothing about a shell reaches the control plane.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `terminal.control.take` | `mutation` | `TerminalControlTakeRequest` | `TerminalControlTakeResponse` — daemon JSON-RPC ONLY in V1 (no control-plane route; [Spec-002 §Required Behavior](../../specs/002-machine-registration.md#required-behavior) transport posture) |
| `terminal.flowControl.update` | `mutation` | `TerminalFlowControlUpdateRequest` | `TerminalFlowControlUpdateResponse` — daemon JSON-RPC ONLY (the same V1 transport posture as the lease method: the shell's read loop this drives is daemon-local, so no other party can act on the signal). Not a lease operation — consumed by [Plan-021](../../plans/021-terminal.md) T-021-3B-5 |

**One lease per shell.** A session opens as many shells as the machine can hold, each its own tab, and the write lease is keyed per shell rather than per session: `terminalId` is a required member of the take request and of the flow-control signal below, and every `terminal.control.changed` broadcast carries it, so the holder is named PER SHELL: so one device can hold one shell while another of the account's devices — or an agent's running command — holds another. Without the key a take on one tab would silently move every other tab's lease, and the lease line under the tab strip could not speak for the active tab alone. The identifier is the daemon's own handle for that shell; no client mints one. The daemon's own lease record is keyed per shell with it, so two shells' transitions never serialize against each other.

**No release verb.** Each binding of a shell's lease is a connection and the output subscription of the pane it took or wrote to the shell through; a further connection or pane of the holding device that takes the shell, or a further pane of a bound connection that writes to it, joins the hold with a binding of its own. The connection ending or the subscription closing ends that binding, and the hold ends with its last. A device gives a shell back only by another device taking it, or by the last of those bindings ending: the socket dropping, a lid closed mid-command included, which is the disconnect auto-release (a connection's end is read before the ends of the subscriptions it carried), or the pane closing, which is the pane-closed auto-release, so closing a pane gives back this device's leases on that pane's shells unless another of its panes took them too, and the shells keep running. Nothing on any screen releases a shell, so no operation does.

**The lease version.** Every change of a shell's holder raises that shell's lease version, a whole number that is zero before anyone has held the shell, by one. The daemon never gives a terminal id to a second shell, so one id's versions always count one shell's changes. `terminal.control.changed` carries the version after the change, and the shell's `terminal.subscribe` entry and the scrollback frame that opens its `terminal.output.subscribe` carry the version of the holder they name, so a client folding all three keeps whichever reading carries the higher version: a change delivered after a newer listing never undoes it.

**The forced take.** `terminal.control.take` carries a `force` member rather than a second method, because the act is the same act under a stronger precondition. A forced take moves the shell's lease off ANOTHER OF THE ACCOUNT'S DEVICES, broadcasts `terminal.control.changed` with the reason `takenByForce`, and never touches the foreground process — the handoff lands between write frames, so a running program is untouched and the displaced device loses only a half-typed line. It is **refused while an agent run's command holds the shell**, and that refusal is a rule, not a courtesy: the person stops that command from its row, or pauses or interrupts the run, and the hold ends when the command ends or the run leaves `running`, whichever comes first. The refusal is what makes the agent-path hold different from the device-path hold, so an agent-held shell is NOT the idempotent self-retake case even though both holds sit on the same device: a run's hold is a holder of its own, named on the lease record and on every broadcast as `holderRunId`, which is exactly what the precondition reads.

```ts
interface TerminalControlTakeRequest {
  sessionId: SessionId; // no caller field on the wire — the caller is the connection's device, per the transport rule below
  // The shell this lease is for. The lease is one per shell, so every take names its shell.
  terminalId: string;
  // The caller's own `terminal.output.subscribe` subscription to this shell: the pane the take is
  // made from, refused `terminal.output.subscriptionNotFound` when it is not the calling
  // connection's open subscription to this shell. The hold is bound to it; its close ends that
  // binding, and the hold ends with its last.
  outputSubscriptionId: SubscriptionId;
  // A forced take moves the lease off another of the account's devices. Absent or `false` is the
  // ordinary first-acquire take, which refuses `terminal.control.heldByOther` against a live
  // holder.
  force?: boolean;
}

interface TerminalControlTakeResponse {
  terminalId: string;
  holderDeviceId: string; // the calling DEVICE's identifier — first-acquire-holds, or the force, succeeded
}
```

**The renderer's back-pressure signal.** `terminal.flowControl.update` is the daemon-facing operation behind the renderer terminal's own flow control, declared per shell by each connection watching that shell: the connection declares the shell paused when its terminal says it is behind, and resumed once it has caught up. The daemon pauses the shell's read only while every live watcher of that shell is behind, so a flooding process is slowed where it is producing rather than filling the renderer and losing output at a discard watermark ([Plan-021](../../plans/021-terminal.md) T-021-3B-5, which consumes this method and maps the pause onto the daemon's per-shell read loop in `sidekicks-terminal`: the loop stops draining the PTY, so the kernel buffer or ConPTY's 1 MiB pipe fills and the child blocks on write, and it reads again on resume). A single watcher that falls behind while another keeps up stops receiving output and catches up from the shell's scrollback window or from a snapshot, so one slow device never freezes a healthy one, and a connection's behind state clears when that connection ends. **It is keyed by the shell and the watching connection**: `terminalId` is a required member, because a session opens several shells and a pause on one never stalls another, and the connection is the caller's own, known from the transport and never a request member. **One method with a boolean rather than a pair**, because the renderer is declaring a state it is in rather than asking for two different acts, and a declared state is idempotent — the same value twice is the same state and changes nothing. It is **not gated by the write lease**: it moves no bytes toward the shell and asserts no authority over it, so making it lease-held would let a device without the lease be flooded by its own terminal with no way to say so. It mints **no error code**: a call naming a shell its session does not have is an accepted no-op, because a back-pressure signal racing a closing shell is ordinary and a refusal would hand the client something it can do nothing about.

```ts
interface TerminalFlowControlUpdateRequest {
  sessionId: SessionId; // no caller field on the wire — the caller is the connection's device, per the transport rule below
  // The shell this connection is declaring its state for; the daemon's own handle, as on the take.
  terminalId: string;
  // The state this connection is declaring for that shell: true while it is behind, false once it has
  // caught up. Not a pair of verbs — the same value twice is the same state.
  paused: boolean;
}

interface TerminalFlowControlUpdateResponse {
  accepted: true; // the uniform lifecycle-success shape this document already uses; nothing is read back
}
```

Refusals are typed in [Error Contracts §Terminal](./error-contracts.md#terminal): holder identity is session-visible presence metadata (the `terminal.control.changed` broadcast exposes it to the account's own devices); a take while another of the account's devices holds the lease returns `terminal.control.heldByOther` with `data.fields.holderDeviceId`; a device's first write to a shell nobody holds takes that shell for the connection it came on and the output subscription the write names, broadcast `reason: 'taken'`, and lands, so of two devices writing at once exactly one takes it; any other write from a writer the hold is not bound to, another connection of the holding device included until it takes the shell, returns `terminal.control.notHeld`, and a bound connection's write through another of its panes' subscriptions binds that subscription too. A take by the holding device is idempotent success — its connection and subscription join the hold, no transition occurs and nothing broadcasts. A take or write naming a subscription that is not the calling connection's open subscription to that shell returns `terminal.output.subscriptionNotFound`, and every request but the flow-control signal naming a shell its session does not have returns `terminal.notFound`. Every successful transition broadcasts `terminal.control.changed` ([Spec-005 census](../../specs/005-session-event-taxonomy-and-audit-log.md#terminal-control-sessionlifecycle)), authored by the terminal-owning daemon; transitions include the auto-releases — holder disconnect, a closed pane and the agent-run release (the end of the command the run took the shell for, or the acquiring run's first lifecycle transition out of `running` after an agent-path take, whichever comes first; the acquiring run and its command are set by the daemon on the lease record, with the agent read from the run, never taken from a request field, and move to the new run on an agent-path take from a different run on the same device, which broadcasts like any change of holder; an agent-path take off a device's hold keeps that hold aside with its bindings, and the agent-run release hands the shell back to it, naming that device as the holder, while one of those bindings is open, and to nobody otherwise). A take broadcasts `reason: 'taken'`, a forced take `'takenByForce'`, and the auto-release classes `'autoReleasedDisconnect' | 'autoReleasedPaneClosed' | 'autoReleasedCommandEnded' | 'autoReleasedRunIdle'` ([Spec-002 §Required Behavior](../../specs/002-machine-registration.md#required-behavior)); every broadcast carries `terminalId` and `leaseVersion`, and `previousHolderDeviceId` names the holder the change ended, `null` only on a take of a shell nobody held, so every release names one. A client reads a broadcast carrying `released` or `autoReleasedAuthorizationLost` as an unread transition. The take request carries no caller field: the caller is the connection's device. A local daemon JSON-RPC caller is the **device on the machine**, the daemon's own recorded local device, and the machine's own agent runs take a shell for each command through the daemon's in-process lease authority on that **same device** (no wire hop), but a run's hold is a holder of its own. The lease record keeps the run, and the `terminal.control.changed` broadcast names it as `holderRunId`, absent while a device holds the shell, while `holderDeviceId` stays the machine's own device identity; the agent is read from the run, so every device reads that an agent's running command holds the shell and is offered the run's own stop rather than a take, and a take against a run's hold — from the machine's own device included — is refused with `terminal.control.heldByOther` rather than treated as the idempotent self-retake case. A linked device's take binds the **device identity** its channel's handshake proves ([§Authenticated Principal And Authorization Model](./api-payload-contracts.md#authenticated-principal-and-authorization-model)) and rides the terminal-byte channel per Spec-002's forward constraint — so `holderDeviceId` and the idempotent self-retake comparison are well-defined on every path that can reach the lease authority.

## Plan-025 — Remote Control Relay

```ts
// RelayNegotiation — one relay connection per machine key and, for each machine, one per device key.
// No session appears here: one channel joins one device and one machine and carries every session
// on that machine.
interface RelayNegotiationRequest {
  machineId: MachineId; // the machine the connection reaches: the caller's own machine, or the machine a device opens its channel to
  transportPreferences: string[]; // e.g. ['websocket', 'http2']
}
interface RelayNegotiationResponse {
  relayEndpoint: string; // the WSS URL the caller dials
  // the forwarding object's name on the Workers relay, the machine id and its continent key; absent
  // on the Compose relay, whose one process forwards every channel
  forwardingObject?: string;
  // Only when the native relay serves delegated DNS for this machine.
  webPortZone?: Hostname; // <machine label>.<relay domain>, without a trailing root dot
  // where each end asks its public address for the direct path, as host:port:
  // `stun.cloudflare.com:3478` on the Workers relay, the relay's own UDP 3478 on the Compose relay
  stunAddress: string;
  transportProtocol: "websocket";
  connectionToken: string; // short-lived connect token bound to the calling device or machine and to the machine it reaches; a token presented for another device or machine is refused, and an expired one is refused
  ttl: number; // 300 seconds
}

// The control plane keeps no presence record and no session. Whether a device is connected is read
// from its relay connection onto `device.subscribe` (§Device, Statement Chain And Push Method
// Registry). After a reconnect the
// device runs a fresh handshake on its channel and reopens its sessions over it, each stream resuming
// from its last event through the machine's own `session.*` methods.
```

**Relay negotiation.** The signed `relay.negotiate` call uses the live sign-in’s enrolled computer or confirmed device link. A computer must have Remote Control on at both ends when reaching another computer. A target without a known forwarding object on Workers answers `relay.connectionFailed` with `reason: "unreachable"`.

The client dials `relayEndpoint` unchanged on the issuer’s WSS origin. The last segment of `/relay.connect/{pair}` is the unpadded base64url encoding of the UTF-8 JSON object `{peer, machineId}` in that order, with the typed `PeerId` including its kind. The issuer signs the exact segment as the PASETO v4.public implicit assertion for audience `relay-connect`. The handshake offers `paseto-v4` and the unpadded base64url encoding of the token in `Sec-WebSocket-Protocol`. The relay echoes only `paseto-v4`.

**Shared-port forwarding.** Only the native relay may send kind 4 (`PortOpen`) to a listening machine. It assigns a fresh route and carries one nonzero unsigned 16-bit port in network byte order, with no device identity. The same socket carries opaque TLS in `Data` and an empty `Close` for that route. Workers and device callers cannot open a port route.

**The channel.** Each channel is the Noise Protocol Framework's KK handshake and transport in one of two profiles, run afresh on every connection and every 10 minutes on a long one ([Spec-027 §The encryption envelope](../../specs/027-remote-control.md#the-encryption-envelope)). The connection's first frame, before any handshake message, is `{channelVersion, profiles}`: the channel version and the profiles the connecting device runs, in its order of preference. The machine answers `{profile}`, the first of them it also runs, or closes the connection with `channel.noCommonProfile` ([Error Contracts §Relay](./error-contracts.md#relay)), with nothing to fall back to. Both ends bind the offer and the answer into the handshake's prologue. A profile is one full Noise protocol name, and there are two, `Noise_KK_25519_AESGCM_SHA256` offered first and `Noise_KK_25519_ChaChaPoly_SHA256` second, on `snow` (built with `ring-accelerated`) on the machine. The first frame's shape, the profile names and `channel.noCommonProfile` are wire, so they live in `crates/sidekicks-contracts`, and the web client and the iPhone app share `@ai-sidekicks/channel` in `crates/sidekicks-client/js/`, which imports their generated TypeScript.

Each carrier sends whole messages of at most 65,535 bytes, in order. The prologue is the original UTF-8 JSON offer followed immediately by the original answer. Each initial handshake message is `0x00` followed by the Noise KK message with an empty payload. Thereafter the plaintext of one sealed message is exactly one lane frame, `0x81` alone for cut-over, or `0x80` followed by a fresh KK message with an empty payload. Every ten minutes the connecting device starts that exchange on the original profile and prologue. It pauses writes and continues opening earlier traffic until the reply. The machine seals its reply under the old keys before switching both directions. The device switches on opening that reply. Each carrier has its own keys and deadline, including an idle relay after cut-over.

**The direct path's setup.** Two methods, served only in the channel's method table, so the local socket answers them as an unknown method ([Spec-027 §The direct path](../../specs/027-remote-control.md#the-direct-path)):

```ts
// channel.directPath.subscribe — the device's offer; a subscription whose value is the newest
// state, the whole candidate list of this generation each time. A newer offer ends the older
// subscription, so the subscription is the ICE generation. The offer carries no candidates.
// Refused `channel.directPath.offerInvalid` (invalidArgument) for an offer the machine cannot
// read, and `channel.directPath.alreadyDirect` (failedPrecondition) for a fresh offer while the
// connection rides the direct carrier, where a device restarts ICE instead.
// Offers, answers and candidate lines are nonblank and cannot contain NUL.
// Each SDP can hold 65,536 code points. Each candidate can hold 4,096 code points.
interface ChannelDirectPathSubscribeRequest {
  offer: string; // the offer's SDP
}
interface ChannelDirectPathState {
  answer: string; // the answer's SDP
  candidates: string[]; // the machine's candidates of this generation so far
  restartRequests: number; // raised when the machine asks the device to restart ICE
}

// channel.directPath.candidate.add → `{}`; a candidate for a subscription that is no longer the
// current generation is answered `{}` and dropped, never refused.
interface ChannelDirectPathCandidateAddRequest {
  subscriptionId: SubscriptionId;
  candidate: string;
}
```
