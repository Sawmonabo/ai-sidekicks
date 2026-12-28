# Attention Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-016 — Notifications And Attention Model

```ts
// `attention.subscribe`: the machine's whole attention projection, served live: the first emission
// is the whole projection, then one emission per change. The bell's count and its list, the app
// icon's count and the operating-system notification are all read from it, and from nothing else.
// With no session named, the whole projection across every session and workflow run, with each
// provider's build entries. Naming a session narrows by D-016-4: scope "run" requires runId, and
// runId is admissible only with scope "run". A scope goes only with a session: a request with a
// scope and no sessionId is refused at parse.
interface AttentionSubscribeRequest {
  // Main requests the poster role only on a local machine-wide subscription.
  bannerPoster?: boolean;
  sessionId?: SessionId;
  scope?: "run" | "session";
  runId?: RunId;
}
// One emission of the stream: the whole projection.
interface AttentionProjection {
  items: AttentionItem[];
  // On a linked device's whole projection only. One group per decision window,
  // strongest first. Apply the device's own switches and post the first enabled
  // candidate when the decision is new. A fresh subscription is a baseline.
  // The machine applies mute and quiet rules, each Notify step stands alone.
  // collapseId is the same tag as the corresponding sealed push.
  // deviceVersion is the machine attention version of this entire read,
  // even when there are no banners. Each decision retains its own version.
  deviceVersion?: number;
  deviceBanners?: {
    decision: number;
    entryId: string;
    collapseId: string;
    kind: "waitingOnYou" | "finished" | "failed" | "notifyStep";
  }[][];
  // Local machine-wide reads tell the login task whether the desktop is handling banners.
  hasBannerPoster?: boolean;
  // Only the elected desktop gets a delivery route. A standby takes over on disconnect.
  bannerDelivery?: "desktop" | "service" | "unavailable";
}

interface AttentionItem {
  id: string;
  // The MOMENT this entry speaks for — the session or run and the episode it is in, or on a
  // `providerBuild` entry the installation and its build, minted by the projection and never composed
  // by a client: `run:<runId>`, `workflowRun:<workflowRunId>`, `plan:<planId>`,
  // `session:<sessionId>`, for a Notify step `notify:` and 32 hex digits of the BLAKE3 hash of its
  // run, node and execution index, and for a `providerBuild` entry `providerBuild:` and 32 hex
  // digits of the BLAKE3 hash of the provider, canonical place, selected command path and build.
  // Each of the last two also serves as that entry's `id`. Every form fits in 64 bytes. Every
  // operating-system notification carries it, so a subject that moves from waiting to finished
  // while nobody is looking REPLACES its banner in place instead of standing a second one beside
  // it: the waiting entry and the finished one that follows it share this id. It is deliberately
  // not `id` and deliberately not the state — an id per entry would post a second banner for the
  // same subject, and an id carrying the state would defeat the replacement it exists to make
  // possible. The notifications list groups by it too, one line per moment. The main process posts
  // from this projection and from nothing else: a `pending` entry only while no console window is
  // focused (a workflow's Notify step posts either way), and it withdraws the banner when the entry
  // resolves, when its session or run is deleted, or when the daemon stops keeping its entry (seen,
  // more than a day old and with no web-address message waiting), a Notify step's never — so
  // answering on another device clears it here. An installation's next build replaces its
  // `providerBuild` line. An installed build also leaves after a day. An available build
  // leaves when the offer ends and has no timer. With the app not running,
  // the daemon starts the app's own program with no window to post the banner, and that process
  // exits.
  momentId: string;
  sessionId?: SessionId; // absent exactly on a `providerBuild` entry, which belongs to no session
  runId?: RunId | WorkflowRunId; // the agent or workflow run, absent on a session aggregate
  // An agent working in a workflow has a run id of its own. Clicking its notification opens
  // the containing workflow. A Notify step always carries the workflow's id in runId.
  workflowRunId?: WorkflowRunId;
  // The name the entry is shown under — the session's name, or the run's name on a run's entry;
  // an untitled session reads `New chat` for a chat and `New session` for a project session — and
  // the word the line reads after it (`Waiting on you`, `Finished`, `Failed`, or a Notify step's
  // own notice text). A banner says the name and the state and nothing else. The name is composed
  // each time the entry is read and never stored, so a rename shows on every entry at once.
  displayName: string;
  stateWord: string;
  // The console draws four kinds from these: `Waiting on you` (`pendingApproval`, `pendingInput`;
  // counted, and withdrawn when resolved), `Finished` (`runCompleted`) and `Failed` (`runFailed`),
  // listed under `Earlier` and never counted, and a workflow's Notify step (`workflowNotify`),
  // listed under `Earlier`, never counted and never withdrawn. A Notify step is one informational
  // entry with no event of its own. A provider's new build (`providerBuild`) is none of the four:
  // one informational entry per installation and build under `Earlier`, never counted, always `withheld` and
  // excluded from OS banners, pushes, web-address messages and digests. Its line opens
  // that provider's section of Settings › Providers. The active window uses the same ID
  // to follow the update in one app toast, including the Update action on an offer.
  trigger:
    | "pendingApproval"
    | "pendingInput"
    | "runCompleted"
    | "runFailed"
    | "workflowNotify"
    | "providerBuild";
  // present exactly on a `workflowNotify` entry, which is informational and carries its run: the
  // step that posted it
  stepId?: string;
  // Present exactly on a `providerBuild` entry: the line reads `Claude Code updated · 2.1.293 →
  // 2.1.294` with `What's new`, which opens the provider's official release notes for the new
  // version, or, with no `fromVersion`, a build only available to a provider the person keeps from
  // updating itself, `Claude Code 2.1.294 available`. `releaseNotesAddress` is that `https:`
  // address, minted by the provider's driver for the new version, present exactly with
  // `fromVersion`.
  providerBuild?: {
    provider: ProviderId;
    place?: Place; // Windows or the named distribution on a Windows host
    fromVersion?: string;
    toVersion: string;
    releaseNotesAddress?: string;
  };
  severity: "actionable" | "informational";
  // What became of the entry's banner; absent until the daemon decides it, and the main process
  // posts only a `pending` entry. The daemon writes `withheld` when it decides the entry for a kind
  // this machine's settings switch off, for the master switch off, or for a muted session's
  // `Finished` or `Failed`, and starts no windowless app for it, and `pending` otherwise; a
  // `providerBuild` entry is always `withheld`, written by no decision; the main process settles a
  // `pending` entry once through `attention.banner.settle`, so a banner is never posted twice. The
  // daemon itself writes `withdrawn` over a `pending` or `posted` entry when its moment resolves,
  // and over a `Finished` or `Failed` one on `session.muted`; when the entry is deleted with its
  // session or run, or retired once seen and more than a day old, the main process withdraws its
  // banner. A Notify step's is never withdrawn.
  bannerState?: "pending" | "posted" | "withheld" | "withdrawn";
  // Where the entry's message to the person's web address stands, and how many sends it took; both
  // present exactly when the entry is sent to a web address.
  webAddressState?: "pending" | "delivered" | "undelivered";
  webAddressAttemptCount?: number;
  // The canonical event that triggered this; absent on a `providerBuild` entry, which is derived
  // from its row in the daemon's record of each provider's builds.
  sourceEventId?: string;
  createdAt: string;
  // set once the state that produced the entry resolves; absent means outstanding
  resolvedAt?: string;
  // The entry's subject's seen fact: a session's entry reads its session's, a workflow-run entry
  // its run's; absent on an entry with no session.
  seen?: boolean;
}

// `attention.banner.settle`: called by this computer's main process alone: records what became of
// an entry's banner. A no-op once the entry is past `pending`. A settle from another device for
// this computer's entry is ignored: it answers `{}` and changes nothing, and only this computer's
// elected poster counts as a main process connected. With service delivery a posted decision
// asks the daemon to post over its persistent connection before recording the result.
interface AttentionBannerSettleRequest {
  entryId: string;
  state: "posted" | "withheld" | "withdrawn";
}

// `attention.seen.update`: marks a subject seen: a session, or a workflow run in it, which keeps a
// seen fact of its own. It is the one seen-or-unseen fact the sessions list's done dot, the bell's
// `Earlier` group and the email digest read. A runId the session does not hold is refused with
// `workflow.run.notFound`.
interface AttentionSeenUpdateRequest {
  subject: AttentionSeenSubject;
}
interface AttentionSeenSubject {
  sessionId: SessionId;
  runId?: WorkflowRunId; // present when a workflow run was opened rather than the session
}

// Delivery beyond this machine's screen. The switches are the machine's settings file's; these
// verbs hold the channels' secrets and report what each channel last did. Apart from the signing
// secret, returned once when it is minted or made new so the receiver can be set up, no secret is
// on a reply, an event, a log or an error. A call that takes nothing takes `EmptyPayload`, and one
// that reads nothing back answers `EmptyPayload`.
interface AttentionDeliveryOutcome {
  at: string;
  // storeUnavailable: the keychain refused, locked or unavailable, or the address is saved with its
  // signing secret missing or damaged (not `whsec_` and base64), so nothing was sent.
  result:
    | "delivered"
    | "refused"
    | "unreachable"
    | "timedOut"
    | "signInRefused"
    | "notEncrypted"
    | "storeUnavailable";
  cause?: "locked" | "unavailable" | "secretMissing" | "secretDamaged"; // on storeUnavailable alone
  // On the email digest's `refused` alone: `address`, refused before the message, or `message`,
  // refused after it.
  stage?: "address" | "message";
  // Failed SMTP exchange only, including sign-in and STARTTLS. Never the server's text.
  smtpCode?: number; // 200–599, including an unexpected positive reply
  httpStatus: number | null; // null where the address gave no answer
  undelivered: number;
}
interface AttentionMailboxRequest {
  // The recipient and transport the person reviewed. The interval and switch do not identify it.
  expected: EmailDigestSettings;
}
interface AttentionDeliveryListResponse {
  // A keychain failure affects only its own field. Both last outcomes stay visible.
  webAddress: {
    address:
      | { state: "empty" }
      | { state: "saved"; host: string } // scheme and host only
      | { state: "unavailable"; cause: "locked" | "unavailable" };
    lastOutcome: AttentionDeliveryOutcome | null;
  };
  // `knownMailDomains`: the service's mail-server table's keys, aliases and domains, so the page
  // draws `Mail server`, `Port` and `User name` only when the address's domain, as it is typed, is
  // not in the table, matching its domain the way the service's lookup does. `signIn`: the
  // Microsoft sign-in's own state, kept with its token. `microsoftMailDomains`: the table's keys
  // whose server is Microsoft's, so the page draws `Sign in with Microsoft` in the password's place
  // once the address's resolved mail server is Microsoft's (a typed `Mail server` is Microsoft's
  // when it is or ends in `.office365.com`, `.outlook.com` or `.hotmail.com`).
  emailDigest: {
    credentials:
      | { state: "read"; passwordSaved: boolean; signIn: "signedOut" | "signedIn" | "refused" }
      | { state: "unavailable"; cause: "locked" | "unavailable" }
      | { state: "mailboxChanged" }
      | { state: "settingsUnavailable" };
    knownMailDomains: string[];
    microsoftMailDomains: string[];
    lastOutcome: AttentionDeliveryOutcome | null;
  };
}
interface AttentionDeliveryTestRequest {
  channel: "webAddress" | "emailDigest";
}
// The web address's test posts `{text: "Test message from <machine>", kind: "test", at, machine,
// content}`, `content` equal to `text`, once, with no retry and no outcome row written; its
// outcome's `undelivered` is the channel's current count. The page settles on its result:
// `delivered` `Sent. The address answered 200.`, `refused` `The address answered <status>.`,
// `timedOut` `The address did not answer in 15 seconds.`, `unreachable` `The address could not be
// reached.`, and `storeUnavailable` by its cause: `locked` `Nothing was sent: the keychain is
// locked.`, `unavailable` `Nothing was sent: the keychain could not be opened.`, `secretMissing`
// `Nothing was sent: the signing secret is missing. Make a new secret.` and `secretDamaged`
// `Nothing was sent: the signing secret is damaged. Make a new secret.` The refusal
// `attention.delivery.storeUnavailable` settles the test with the same line its cause names.
interface AttentionDeliveryTestResponse {
  outcome: AttentionDeliveryOutcome;
}
interface AttentionMailPasswordUpdateRequest extends AttentionMailboxRequest {
  // Bound to this recipient, server, port and user name. A missing address or server, or a
  // server requiring Microsoft sign-in, refuses the save as attention.delivery.notConfigured.
  password: string; // sealed in the credential store or secrets.json, never read back
}
// `attention.mailAccount.signIn` answers the Microsoft sign-in page's address for the client to
// open. One attempt runs at a time: a second press ends the first, and an attempt ends 15 minutes
// after it opened. `attention.mailAccount.signOut` removes the signed-in token.
interface AttentionMailAccountSignInResponse {
  authorizationUrl: string;
  // The service log's position before the attempt so a prompt browser reply cannot be missed.
  afterCursor: EventCursor;
}
// The payload of `attention.mailAccount.signIn.completed`, appended at every sign-in attempt's end;
// the page reads `attention.delivery.list` again on it.
interface AttentionMailAccountSignInCompletedPayload {
  outcome: "success" | "failure";
  reason?: "canceled" | "expired" | "differentAccount" | "failed" | "locked" | "unavailable";
}
interface AttentionWebAddressUpdateRequest {
  address: string; // an http or https address with a host; any other text is refused
}
interface AttentionWebAddressUpdateResponse {
  host: string; // the saved address's scheme and host
  signingSecret: string | null; // minted by the first save and shown once; null on every later save
}
interface AttentionWebAddressSecretRotateResponse {
  signingSecret: string; // shown once
}
// `attention.webAddress.delete` waits for the attempt in flight, then removes the channel's outcome
// row and drops every waiting message, uncounted, then removes the address and its signing secret.
// Refusals: `attention.delivery.storeUnavailable` (`cause: locked | unavailable`),
// `attention.delivery.notConfigured` (`missing: address | password | mailServer | signIn | mailboxChanged`; also
// `secret.rotate` with no address saved), `attention.delivery.signInUnsupported` (`signIn` where the
// resolved mail server is not Microsoft's), `attention.delivery.signInFailed` (`signIn` that cannot
// be started) and `attention.webAddress.notAnAddress` (`update` on text that is no address).
```

> **Scope and aggregate carrier (Plan-016 D-016-2).** `runId` is the scope discriminator: an item carrying it is run-scoped, an item omitting it is the session-scoped aggregate that [Spec-017 §Required Behavior](../../specs/017-notifications-and-attention-model.md#required-behavior) requires alongside run scope. There is no separate aggregate type and no aggregate-only field. On an aggregate, `severity` carries the aggregation over its contributors, the session's unresolved waiting entries and its informational entries not yet seen — `actionable` while **any** contributor is actionable, `informational` only when every contributor is — per [Spec-017 §Default Behavior](../../specs/017-notifications-and-attention-model.md#default-behavior), while `trigger` and `sourceEventId` are taken from one deterministically selected representative contributor: highest severity first (`actionable` before `informational`), then earliest `createdAt`, then lexicographically smallest `id`. Because the representative is a real contributor rather than a synthesized placeholder, `sourceEventId` always resolves on an aggregate and stays non-optional. Aggregates are read-projection-only: `attention.subscribe` returns them and no delivery carries one — a banner, a web-address message or an email line speaks for the single canonical trigger that caused it, so no aggregate is ever delivered and no per-contributor fan-out is inferred from one. Canonical statement: [Plan-016 §API And Transport Changes](../../plans/016-notifications-and-attention-model.md#api-and-transport-changes) and [Plan-016](../../plans/016-notifications-and-attention-model.md) D-016-2.

## Sealed push notice

A linked device hands its switches and public push key to each machine with `device.notificationSettings.update`. A browser also supplies the subscription's Web Push keys. The machine authenticates the sending device from its channel, stores that link's last handoff and removes it on revocation. Remote Control must be active for the machine to send a [sealed notice](./remote-control-payloads.md#device-statement-chain-and-push-method-registry). A device with a live connection handles its own notifications.

The encrypted body contains one UTF-8 JSON `PushNotice` from `attention.rs`.

- `show` carries `type`, `machineId`, `sessionId`, `momentId`, `collapseId`, `displayName`, `stateWord`, `kind` and `at`. A workflow adds `workflowRunId`. With multiple machines the notice includes `machineName`. The kind is `waitingOnYou`, `finished`, `failed` or `notifyStep`. Only the Notify step supplies its own message. If the provider envelope would overflow, the machine shortens display text with an ellipsis. The session retains the full text.
- A browser's `show` includes `web.decision` for the visible notification and `web.version` for the machine snapshot that supplies its withdrawals and optional badge. The browser preserves newer decisions, including after a delayed push. Several notices can share one version. Web Push always includes a visible alert.
- `web.waits.collapseIds` lists all waiting tags when there are at most 32. With more, it covers one complete interval of the machine's ASCII moment ids, strictly above `after` and up to and including `through`. A missing bound extends to that end of the order. The next accepted handoff continues after the upper bound, restarting from the beginning after the last interval. Only a wait inside the interval, on this machine and through the snapshot version, can close because its tag is missing. This includes waits shown while connected, even after the machine has deleted their entries.
- `withdraw` carries `type`, `machineId`, `momentId` and `collapseId`. Only an iPhone that received an alert for the resolved wait can receive this background update. The machine consumes its receipt before attempting the withdrawal. A replacement leaves nothing to withdraw. A web client closes resolved notices on a visible push or when the app opens.
- Both forms include `waitingCount` only when the device requests the badge. The device replaces that machine's contribution before summing the counts. Use `collapseId` as the notification tag. It remains stable through changes of state and name.

The machine seals the body with HPKE in base mode using X-Wing, HKDF-SHA256 and AES-256-GCM, UTF-8 `sidekicks.push.v1` as the info and empty associated data. The first 1,120 bytes hold the encapsulated key. The rest holds the ciphertext and authentication tag. APNs carries this sequence in `sealed` as standard base64. Web Push carries the sequence inside the subscription's RFC 8291 encryption, so the service worker receives the HPKE bytes after browser decryption.

## Attention Method-Name Registry

Plan-016's attention surface is exposed as the `attention.*` methods below, all on the **daemon JSON-RPC transport**: the attention projection is a daemon-local projection rebuilt from canonical session and run state per [ADR-016](../../decisions/016-shared-event-sourcing-scope.md) — the `transcript.*` posture in transcript-payloads.md — and the delivery channels' secrets and outcomes are this machine's. They register against the Plan-005-partial daemon `MethodRegistry` per the §5 substrate-vs-namespace carve-out (the §2 `crates/sidekicks-ipc/src/` row's Plan-016 `attention.*` entry). Method names follow the [wire-name grammar](./local-ipc-payloads.md#wire-name-grammar).

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `attention.subscribe` | `subscription` | `AttentionSubscribeRequest` | `SubscribeAcknowledgmentResponse`, then `AttentionProjection` emissions |
| `attention.banner.settle` | `mutation` | `AttentionBannerSettleRequest` | `EmptyPayload` |
| `attention.seen.update` | `mutation` | `AttentionSeenUpdateRequest` | `EmptyPayload` |
| `attention.delivery.list` | `query` | `AttentionMailboxRequest` | `AttentionDeliveryListResponse` |
| `attention.delivery.test` | `mutation` | `AttentionDeliveryTestRequest` | `AttentionDeliveryTestResponse` |
| `attention.mailPassword.update` | `mutation` | `AttentionMailPasswordUpdateRequest` | `EmptyPayload` |
| `attention.mailPassword.delete` | `mutation` | `AttentionMailboxRequest` | `EmptyPayload` |
| `attention.mailAccount.signIn` | `mutation` | `EmptyPayload` | `AttentionMailAccountSignInResponse` |
| `attention.mailAccount.signOut` | `mutation` | `EmptyPayload` | `EmptyPayload` |
| `attention.webAddress.update` | `mutation` | `AttentionWebAddressUpdateRequest` | `AttentionWebAddressUpdateResponse` |
| `attention.webAddress.secret.rotate` | `mutation` | `EmptyPayload` | `AttentionWebAddressSecretRotateResponse` |
| `attention.webAddress.delete` | `mutation` | `EmptyPayload` | `EmptyPayload` |

**One live feed.** `attention.subscribe` is a live read in the manner of `agent.command.subscribe`: its first emission is the whole projection and each later one follows a change, so the bell, the list, the app icon's count and the operating-system notification read one feed, the main process holding its own subscription beside the renderer's. `attention.banner.settle` is called by the main process alone, including the windowless process the daemon starts to post a banner while no app runs, which settles the entry and exits.

**The preferences are the machine's settings file's.** The daemon keeps no notification preferences of its own. The delivery list and mail password methods compare `expected` with the saved recipient, server, port and user name. A mismatch leaves the credentials untouched. The list reports `mailboxChanged` for the mail credential alone and a password change returns `attention.delivery.notConfigured` with `missing: mailboxChanged`. `Notify me outside the app`, the four kinds beneath it (`Waiting on you`, `Finished`, `Failed`, `Notify steps`, each on by default), the web address's switch and kinds, and the email digest's settings other than its password are this device's, kept in the machine's settings file (settings-payloads.md §Settings Surface Reads And Writes); the daemon reads them, with the session's mute, each time it writes an entry, and no preference gates a withdrawal.

**Delivery off this screen is the machine's own.** The daemon accepts `attention.delivery.*`, `attention.mailAccount.*`, `attention.mailPassword.*` and `attention.webAddress.*` only on a local connection. It rejects requests for these methods routed to another machine or forwarded from another device. The recipient, mail server, port, user name, schedule and notification switches remain available through the shared `machine.settings.*` methods. `Email me what I have not seen` is off by default. When on, the service sends at most one email per period — an hour, four hours or a day, a day by default — through the person's own mail account. The service resolves the address's domain using Nodemailer's maintained well-known services list (MIT-0), carried as data. Microsoft accounts send through Microsoft Graph. Password accounts send through `lettre` over TLS only (TLS from the start on port 465 and required STARTTLS on every other port, defaulting to 587), so a server that will not encrypt is refused before the password is written. The digest lists each `Waiting on you` still unresolved and each `Finished`, `Failed` or Notify-step moment whose session or run has not been opened since, each once, never a muted session's `Finished` or `Failed`, and names each session or run, its state, its time and its `sidekicks://` address, never what was said. `Send to a web address` is off by default. When on, the service sends one Standard Webhooks-signed JSON `POST` per moment of the kinds picked for it (`text`, `kind`, `state`, `subject`, `momentId`, `at`, `machine`, `link` and `content`, equal to `text`; never what was said), never for a muted session's `Finished` or `Failed` and nothing for a withdrawal, and only while no console window is in front on any device, except that a workflow's Notify step always sends. The address is saved only with an `http` or `https` scheme and a host; success is a 2xx answer within 15 s and a redirect is a failure; a failed send is retried at 5 s, 5 min and 30 min, a try the keychain refuses, or one whose signing secret is missing or damaged, counting as `storeUnavailable` with its cause, with at most 100 waiting, the oldest dropped and counted past that, and turning the switch off drops what waits without counting it. The mail password, the address and its signing secret are sealed in the operating system's credential store, or in the daemon's `secrets.json` file on Linux and on a Mac whose secrets are in it; the address is shown back as its scheme and host only. A push to another of the person's devices is sealed on this machine and sent through `device.push.send` ([Spec-027](../../specs/027-remote-control.md)); the control plane keeps no notification queue, filter or preference. The Rust types live in `crates/sidekicks-contracts/src/attention.rs`; the generated TypeScript keeps `crates/sidekicks-contracts/js/src/generated/attention.ts`, per the api-payload-contracts.md §Source-of-Truth Policy.
