# Provider Account Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-023 — Provider Accounts And Credential Homes

Wire surfaces for [Spec-025](../../specs/025-provider-accounts-and-credential-homes.md). The `provider.account.*` namespace administers this machine's provider accounts: this machine's own client or any linked device may call every verb, and no session may (I-023-1).

Each of the namespace's verbs carries the payload pair named below: the reads `provider.account.list`, `provider.account.subscribe` and `provider.account.usage.list`, and the mutating verbs `provider.account.register`, `provider.account.update`, `provider.account.delete`, `provider.account.current.update`, `provider.account.probe`, `provider.account.credentialHome.reset`, `provider.account.signIn`, `provider.account.signInCode.submit`, `provider.account.signInAttempt.cancel` and `provider.account.memory.import`. `provider.account.subscribe` and `provider.account.usage.list` are grouped with the reads: they mutate nothing and take the same device gate `provider.account.list` does, for the same disclosure reason. `provider.account.probe` is grouped with the mutating verbs for two reasons, and the weaker one is the row write: it writes back the observed health state and its observation timestamp to the probed account's row, and — **atomically with that write** — applies I-023-2's generation rule, which names "a transition of the account's probe result into or out of `authenticated`" as a lifecycle transition. So a probe that observes the same authenticated-ness as the stored row leaves `credentialGeneration` untouched, while one that observes a **crossing** of the authenticated boundary bumps it in the same transaction as the health write. Both directions bump: a repaired credential is a new generation, and a destroyed one must not leave consumers holding a generation that still reads as usable. The verb mints and removes no account. The load-bearing reason for the gate is that it reaches into a credential home and drives provider-side credential I/O. That is account-administration work, so it takes the device gate — this machine's own client or any linked device, and no session — rather than the laxer read gate.

**The probe verb is not the only writer of the stored pair.** Every validation that actually observes an account's authentication state writes it back under the same rule — the deliberate probe above, the registration-time status invocation (Spec-025 §Non-interactive token registration), and the **background health observer** (Spec-025 §Credential-home health observation), which is the third writer and joins the set rather than replacing it. **The generation-bump authority is deliberately NOT widened with it.** `credentialGeneration` still bumps only on I-023-2's credential-home lifecycle transitions, and a background observation is not one, so an observer that bumped on a transient fault would tell every consumer of the generation that the home changed when nothing did — the precise harm the both-directions bump rule above exists to produce **only** when the boundary is genuinely crossed by an act that changed the home. The observer is constrained in what the DAEMON may do to take its reading, not in what the provider may do inside its own home: the daemon never reads, writes or copies credential material, never speaks a provider token endpoint itself, and never puts a provider into external-authentication mode. What it does is ask a provider its own limits question inside that provider's own per-account home, which on one pinned leg renews that login as a side effect — the provider's own rotation, taken by the provider, under the provider's own re-read-before-refresh guard. That is the keep-alive, and it is safe only because the home is daemon-owned and is never the person's own; a renewal of that kind is NOT a credential-home lifecycle transition and moves no `credentialGeneration`. Anything else would make the stored reading a record of _explicit probes_ rather than of _the last validation_, which is what the readiness derivation reads and what `observedAt` claims, and the row records observations.

**The identifier is opaque everywhere.** `ProviderAccountId` is daemon-minted and immutable. No client, driver, or renderer parses it, decomposes it, or uses it to locate credential material — it selects a credential environment and nothing else. It is deliberately not derived from an email, a provider subject id, or any credential value, because those rotate and an identity that rotates cannot key historical spend.

```ts
// ProviderId is the open provider id, `@ai-sidekicks/contracts/provider/id`: text the service checks
// against the registered drivers wherever a request brings one in; a stored row keeps it as written.
type ProviderAccountId = string & { readonly __brand: "ProviderAccountId" };
type BillingMode = "subscription" | "metered" | "unknown"; // `unknown` is the honest-absence arm (Spec-025 §Billing mode) — never rendered as metered

interface ProviderAccount {
  accountId: ProviderAccountId;
  provider: ProviderId;
  credentialGeneration: number; // monotonic; bumps at every credential-home lifecycle transition (I-023-2)
  billingMode: BillingMode;
  // Provider-REPORTED identity, present only where a health observation surfaced it, each member
  // independently optional because a provider may report any subset. User-adjacent PII
  // (Spec-020 §PII Data Map, `provider_accounts` row): a later observation replaces these, and they
  // are never logged, evented, or carried on an error. THIS IS THE WHOLE IDENTITY OF AN ACCOUNT the
  // provider names: the address, the plan as the provider itself names it, and the organization where
  // the plan has one. One email can hold two accounts on different plans, which is why the plan and
  // the organization are part of the identity rather than decoration around a name someone invented.
  observedAccountEmail?: string;
  observedAccountPlan?: string; // the provider's own word for the plan, carried verbatim and never mapped onto a vocabulary of ours; distinct from `billingMode`, which says how the account is paid for rather than which plan it is on
  observedAccountOrgId?: string;
  observedAccountOrgName?: string;
  // Present only on an account added by a pasted token or API key, which the provider names
  // nowhere: the name the person gave it, required at that registration, different from that
  // provider's other account names, and renamed through `provider.account.update`. No other account
  // carries a typed name.
  displayLabel?: string;
  isDefault: boolean; // exactly one per provider, enforced by a partial unique index (I-023-5); the provider's CURRENT account, which `provider.account.current.update` moves
  // The places where the account has a home, one per place a session on it has run in; present on a
  // Windows computer with a WSL 2 distribution and absent elsewhere. `Remove`'s confirm reads it.
  // `Place` is `@ai-sidekicks/contracts/place`'s `"windows" | { distro: string }`.
  homePlaces?: Place[];
  healthState: ProviderAccountHealthState;
  // The OTHER HALF of the stored observation pair (`provider_accounts.health_observed_at`, whose
  // table-level CHECK holds the two set and cleared together). Required-shape and nullable on the
  // reading the four members below take: `null` means no observation has ever been recorded for
  // this account. That is exactly the case a bare `healthState` cannot express — a never-observed
  // account and a probe that genuinely could not decide both project `indeterminate`, and only the
  // timestamp separates them: `null` for the first, a time for the second. It rides the ACCOUNT ROW
  // rather than only `ProviderReadiness.observedAt` because readiness is derived per PROVIDER from
  // the resolved account, so every non-default account in a list reply — and every `accountChanged`
  // notification, which carries this shape — would otherwise carry a state with no age at all and
  // no surface could apply the freshness test the stored reading exists to support. Carried
  // VERBATIM from the column, never re-derived and never defaulted to `updated_at`: a registry read
  // still spawns no provider process, and an edit to a billing mode must not read as a fresh
  // authentication observation.
  healthObservedAt: string | null;
  // The window-start switch sits UNDER `probeEnabled` rather than beside it: on by default, and
  // inert while `probeEnabled` is false, so an account silenced for the observer spends nothing at a
  // window's reset either. It is its own durable value because the two are separately settable in
  // the direction that matters — the person may keep the limits read running and still decline to
  // spend a turn at every reset (Spec-025 §Credential-home health observation).
  windowStartEnabled: boolean;
  // The four members below are nullable-by-absence rather than defaulted: an unobserved fact is
  // reported as unobserved, never as a value the daemon has not seen. They are required-shape
  // rather than additive-optional, the same reading the readiness member takes.
  observedAuthMode: ProviderAuthMode | null; // = `provider_accounts.observed_auth_mode`; null until observed
  loggedInAt: string | null; // RFC 3339 UTC of the sign-in this credential came from; null where neither a brokered sign-in nor a token registration produced it
  // ESTIMATE, and the wire says so in its name. Mode-dispatched from `loggedInAt` by the provider's
  // published issuance interval for that mode; null whenever `loggedInAt` or `observedAuthMode` is
  // null, because an estimate with no anchor is a fabrication. A renderer MUST present it as an
  // approximation ("about N days after sign-in"), never as a deadline the daemon can vouch for —
  // the interval belongs to the provider's issuance policy, which the daemon cannot verify, and at
  // least one pinned leg's horizon is server-rewritable on any refresh.
  expectedReloginAtEstimate: string | null;
  probeEnabled: boolean; // false = the person silenced the background observer for this account; the deliberate probe verb and spawn validation still write the stored pair
  // When the credential was last seen refreshed; null on a token account, which has no refresh, and
  // until a refresh is observed. The page draws it as an age, never a countdown.
  lastRefreshObservedAt: string | null;
  // Wake this computer for this account's window start (set through `provider.account.update`).
  wakeForWindowStartEnabled: boolean;
  // The one-time memory import's recorded outcome, which the account row reads in place of the button
  // once it has run; null until then.
  memoryImport:
    | { outcome: "imported"; count: number; importedAt: string }
    | { outcome: "nothingToImport" }
    | null;
}

// The authentication mode the provider's OWN status surface reports for a home — OBSERVED, never
// assumed, and never derived by the daemon from the shape of a credential file. `unknown` is the
// tolerant arm for "observed, and the provider named a mode this build does not recognize": a
// vendor adding a mode must not fail an observation closed, so the union accepts and records it as
// unknown rather than refusing the observation. `oauthToken` is the ADR-026 D2 class and is the
// mode under which a token-mode account is admitted; the token VALUE is not on this wire.
type ProviderAuthMode =
  | "oauthSubscription"
  | "oauthToken"
  | "apiKey"
  | "external"
  | "none"
  | "unknown";

// NOTE (ADR-026 D2). Credential material appears on EXACTLY ONE input on this wire surface and on
// NO output: `ProviderAccountRegisterRequest.nonInteractiveToken` below. It is write-only — it is
// on no reply, no event, no error, no notification, no metric, and no log line, and no reply type
// in this section carries a token-shaped member of any name. In sum:
// one credential-accepting input, named above, and zero credential-bearing outputs.
// `ProviderAccount` itself still carries none — tokens for interactively-authenticated accounts
// live in the per-account credential home written by the provider's own tooling, the daemon
// brokers refresh without holding values, and the ADR-026 D2 token is sealed in the operating
// system's credential store, or in the daemon's secrets.json on Linux and on a Mac whose secrets
// are in it, rather than in any column or on any payload here.
type ProviderAccountHealthState =
  | "authenticated"
  | "reauthRequired"
  | "homeMissing"
  | "indeterminate"; // probe could not decide — not authenticated, and never a refusal: a session starts and the provider signs in on its own (I-023-3)

// NOTE: no credential-home path appears on `ProviderAccount` or on the readiness reply below. On
// every surface a linked device can reach — the relay included — `credential_home_path` names a
// column and nothing else.

// Readiness is the pre-computed answer to the question run admission will ask, derived by the SAME
// resolution the daemon performs at spawn (Spec-025 §Validation at spawn — fail-closed) and served
// from the account row's STORED last-probe result — a list call spawns no provider process, so a
// surface may poll it; `provider.account.probe` is the deliberate refresh. It AUTHORIZES NOTHING:
// a session starts whatever readiness last reported, and the spawn path re-validates registration
// and the home (I-023-3). Enumerated in full rather
// than aliased off `ProviderAccountHealthState` so a later health arm cannot silently widen this
// client-facing union: it widens ONLY in lockstep with that union, and a new health arm requires an
// explicit readiness arm added here.
type ProviderReadinessState =
  // The first four arms are the resolved account's STORED health state, verbatim. That stored
  // value is the outcome of the last validation — probe reading plus home observation taken at the
  // same moment — so `homeMissing` is a recorded observation, never a live stat() at read time.
  | "authenticated" // last validation said so — advisory (I-023-8)
  | "reauthRequired" // home was present but held no usable credential
  | "homeMissing" // nothing stood at the credential home's path when the observer last looked
  | "indeterminate" // probe could not decide, or none taken yet — NOT authenticated, NOT a failure
  | "noAccount"; // nothing registered for this provider; mirrors `provider.account.notRegistered`
// A provider with accounts always has a current one: its first account takes the mark, and removing
// the current account hands the mark to the earliest-registered account left. So resolution reaches
// no account only where the provider has none.

interface ProviderReadiness {
  provider: ProviderId;
  state: ProviderReadinessState;
  resolvedAccountId?: ProviderAccountId; // present iff resolution reached exactly one account
  // RFC 3339 UTC of the STORED observation this entry's state was read from. Absent in exactly two
  // cases, both about THIS resolution rather than about the machine's probe history: resolution reached
  // no account (`noAccount`), so there is no row to have observed, or resolution reached an account
  // whose observation pair is still unset. Absence therefore never means "no probe has ever been
  // taken on this machine".
  observedAt?: string;
  // Required on every non-authenticated arm and refused on `authenticated`: the schema checks the
  // remedy kind against the state, so a state the person must act on never parses bare. It exists because the spec REQUIRES every non-authenticated
  // surface to display the next action, and no client can compose one — only the daemon knows which
  // account resolution reached and which home it holds. Composed at read time, never stored, so it
  // cannot go stale against the row it describes.
  remedy?: ProviderRemedy;
}

// Guidance for the person that happens to travel structured. The disclosure rule (Spec-025 §Machine
// provider readiness and the sign-in handoff) governs it UNCHANGED and binds the READER: these
// values reach the person's screen and NEVER an event payload, anything the control plane can read,
// a log line, or a refusal envelope. `provider.account.list` takes the SAME device gate as the
// mutating verbs — not the laxer read gate a list verb would otherwise get (Spec-025 §Authorization
// Posture; enforced and tested by Plan-023 T2.4).
//
// A UNION rather than one shape, because the remedy is "the person's next action" and the
// non-authenticated states have four different next actions, each with its own producible field
// set. A single sign-in shape was unproducible on `noAccount`, which has no account to name at all,
// so composing it would have required inventing an account. The discriminant is `kind`, and it is
// NOT redundant with `state`: `reauthRequired` and `homeMissing` map to `pasteToken` on a token or
// API-key account and to `signIn` on every other, an account whose sign-in mode reads `unknown`,
// `none` or `external` or was never observed included; and `indeterminate` maps to `lookAgain`,
// never to a sign-in, because "cannot tell right now" means look again and conflating it with a
// lost login walks a person through a sign-in over a passing fault. A client renders off `kind`
// without re-deriving it.
type ProviderRemedy =
  | ProviderRegisterRemedy
  | ProviderSignInRemedy
  | ProviderPasteTokenRemedy
  | ProviderLookAgainRemedy;

// `state: "noAccount"` — nothing is registered, so there is nothing to sign into yet.
interface ProviderRegisterRemedy {
  kind: "register";
  provider: ProviderId;
}

// `state: "reauthRequired" | "homeMissing"` on an account that signs in through the provider's
// own flow — resolution reached exactly one account, so the account is known and the next action is
// the vendor's own flow.
interface ProviderSignInRemedy {
  kind: "signIn";
  accountId: ProviderAccountId; // REQUIRED on this arm: it is the arm where an account resolved
}

// `state: "reauthRequired" | "homeMissing"` on a token or API-key account (`observedAuthMode`
// `oauthToken` or `apiKey`): it cannot sign in or refresh itself, so the one remedy is to mint a
// fresh token at the provider and paste it, never a sign-in, a retry or a refresh. The paste puts
// back a missing home before it stores the token.
interface ProviderPasteTokenRemedy {
  kind: "pasteToken";
  accountId: ProviderAccountId;
}

// `state: "indeterminate"` — nothing wrong can be seen from here: the next check may settle it, and
// `Check now` (`provider.account.probe`) asks again.
interface ProviderLookAgainRemedy {
  kind: "lookAgain";
  accountId: ProviderAccountId;
}

interface ProviderAccountListRequest {
  provider?: ProviderId;
  // Scopes the readiness derivation to ONE account instead of the provider's default. It exists for
  // a single caller: a run refused on the account plane while bound to an account a saved agent
  // definition or a workflow step pinned
  // (Spec-025 §Machine provider readiness and the sign-in handoff). Without it the post-refusal remedy
  // would necessarily describe the provider DEFAULT — a different account from the one that failed,
  // whose home and sign-in state may be entirely healthy — and the person would be handed a
  // remedy for something that is not broken. When present, resolution is pinned to this account:
  // the registry-shape arm `noAccount` cannot occur (an account was named), and the reply's single
  // readiness entry carries that account's stored reading. An unknown or removed id refuses with
  // the already-registered `provider.account.notFound` rather than silently falling back to the
  // default, which would re-introduce exactly the wrong-account remedy this member removes.
  accountId?: ProviderAccountId;
}
interface ProviderAccountListResponse {
  accounts: ProviderAccount[];
  // The durable quota rows, delivered on the READ because the subscription only follows and never
  // catches up from a snapshot — without this a client opened after a reading, or after a daemon restart, could
  // not reach `provider_account_usage_windows` until another probe or run happened to produce an
  // update. Entries carry the provenance they were OBSERVED under, so a stored window may legitimately
  // carry `source: "run"`; provenance is a property of the reading, never of the transport that
  // delivers it, and a consumer must accept both values here rather than assuming `"probe"`.
  usageWindows: ProviderAccountUsageWindow[];
  // Required, not optional. A reply that could omit readiness would push
  // every client back into deriving it locally, which I-023-8 exists to prevent.
  // Exactly one entry per provider the request selects: never zero, never two. With `accountId`
  // supplied the selection is that account's provider, so the reply still carries exactly one entry
  // — derived against the named account rather than the provider default.
  readiness: ProviderReadiness[];
}

interface ProviderAccountRegisterRequest {
  provider: ProviderId;
  billingMode: BillingMode;
  makeDefault?: boolean;
  // The name the person gives an account the provider names nowhere: REQUIRED with
  // `nonInteractiveToken` on a new registration and on an API-key registration, absent on a sign-in
  // one, OPTIONAL on a token re-supply (`accountId` with `nonInteractiveToken`), whose account
  // already carries its name. Trimmed, and refused when it matches another of that provider's
  // account names under the one fold, `foldName`.
  displayLabel?: string;
  // A re-supply waits for an active sign-in. If the provider cannot confirm the earlier
  // sign-in stopped, `provider.account.signInInFlight` leaves the credential unchanged.
  // Supplying `accountId` replaces the sealed token on that account. The provider must match
  // the stored row and the account must already use a pasted credential. On an account
  // named by the provider, a re-supply with `displayLabel` returns `provider.account.renameRefused`.
  // Without a name it returns `provider.account.notFound`. Omitting `accountId` registers
  // a new account with a new identity. Re-supply exists because the terminal
  // `reauthRequired` remedy is to mint a fresh token and re-supply it, and deregister-then-register
  // would daemon-mint a NEW immutable identity — discarding the spend, quota, and attention history
  // keyed to the account the person is trying to repair. A successful replacement bumps
  // `credentialGeneration` and re-runs the registration-time observation. It reaches the account's
  // running sessions too: each live Claude Code session on the account starts again between turns
  // on the new token and resumes by its id, and a running Codex service is handed the new key
  // without a restart. There is still exactly one credential-accepting input: this adds a
  // selector, not a second credential input.
  //
  // NEVER ADMITTED ALONE. `accountId` names a re-supply, and a re-supply with nothing to supply is
  // not a request this verb can serve: it is not a registration (an identity already exists) and not
  // a replacement (no token accompanies it), so admitting it would leave the caller's intent to be
  // guessed by a handler — and the guess a strict parser makes cheap is the wrong one, since the only
  // reading that touches nothing is a silent no-op reported as success. `accountId` present therefore
  // REQUIRES `nonInteractiveToken` present, enforced at the parse boundary and refused against the
  // absent member. The converse is deliberately unconstrained: a token with no `accountId` is the
  // ordinary token-mode registration of a new account, which is the shape this verb was written for.
  accountId?: ProviderAccountId;
  // THE ONE CREDENTIAL-ACCEPTING INPUT ON THIS WIRE (ADR-026 D2; Spec-025 §Non-interactive token
  // registration). Optional: omitted is the ordinary registration, and the account authenticates
  // through `provider.account.signIn` or the person's own out-of-band sign-in.
  //
  // WRITE-ONLY, and the rule is absolute in the direction that matters: this value is never
  // returned on this verb's response or any other, never logged, never echoed to a terminal, never
  // rendered, never placed in an error message or a diagnostic dump, and never carried in an
  // argument vector (an argv is readable by any process running as the same user). A transport that
  // logs request bodies MUST redact this member by name.
  //
  // A token the provider's own tooling minted: the daemon never mints, exchanges, refreshes, or
  // derives credential material and never speaks a provider token endpoint.
  //
  // Kept as its own item, verified by write-probe-read-delete, and nowhere else: in the operating
  // system's credential store on macOS and Windows, on macOS read and written only through Apple's
  // `security` tool, so any build of the daemon reads it with no prompt; on Linux in one file in the
  // daemon's own data
  // folder, readable by this account alone (mode `0600`), sealed through systemd's credential
  // service where it can seal and plain where not, never the kernel keyring, which a reboot
  // empties. A Mac keeps its items in the same file, plain, from the logged-out service's takeover
  // until `sidekicks daemon uninstall` moves them back, including after that service is turned off
  // in Login Items & Extensions.
  // Where the store cannot take it, registration refuses with
  // `provider.account.credentialSealRefused` carrying `cause: "locked" | "unavailable"` and nothing
  // is stored anywhere. Where the registration-time status observation reports no signed-in mode
  // for it, registration refuses with `provider.account.tokenNotAccepted` and nothing is
  // registered, sealed or replaced. It is NOT written into the credential home: daemon-owned bytes
  // in provider-owned space are indistinguishable to every later reader, the provider's own tooling
  // included. It reaches the provider only on the invocations ADR-026 D2 enumerates — the
  // registration-time status observation, and each provider process of a run bound to this account
  // — and on Claude Code never in an environment variable: the variable the provider documents for
  // it, `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`, names a pipe the daemon writes once per start,
  // so no command the model issues can read the token from its process's environment. The project's
  // own probe re-runs that observation when the project moves to a new Claude Code version. A
  // pasted OpenAI API key on a Codex account is kept the same way, in the credential store and the
  // daemon's memory only, never in Codex's plaintext file mode.
  nonInteractiveToken?: string;
}
interface ProviderAccountRegisterResponse {
  account: ProviderAccount;
}

// The billing mode the person declared is correctable in place. This verb exists because the
// alternative — remove and re-register — is barred by the identity model: `accountId` is immutable
// and deliberately not re-derivable, so re-registering to fix a wrongly declared billing mode would mint
// a NEW identity and orphan the spend history keyed to the old one. A correctable mistake must not
// cost an account its history. The one name the person authors is a token or API-key account's
// `displayLabel`; every other account's identity is what the provider reports, so there is no other
// name here to correct.
interface ProviderAccountUpdateRequest {
  accountId: ProviderAccountId;
  billingMode?: BillingMode; // omitted = unchanged; this is how `unknown` is resolved to a declared mode
  // Rename. Accepted only on an account that carries a `displayLabel`, refused
  // `provider.account.renameRefused` on any other, and refused
  // `provider.account.displayLabelTaken` when it matches another of that provider's account names
  // under `foldName`. Trimmed. Omitted = unchanged.
  displayLabel?: string;
  // The durable per-account opt-out AC-19 requires. Carried on the update verb rather than as a
  // dedicated verb: it is an ordinary mutable account preference, and a verb of its own would add
  // a verb for a boolean. Omitted = unchanged; the column default is enabled, so
  // silence never silences an observer.
  probeEnabled?: boolean;
  // The window-start switch, carried here for the same reason its sibling is: an ordinary mutable
  // account preference, not a verb. Omitted = unchanged; the column default is enabled. Setting it
  // true while `probeEnabled` is false leaves it inert rather than refusing, because the two are one
  // switch under another on the surface and the parent is what silences both.
  windowStartEnabled?: boolean;
  // Wake this computer for this account's window start. The first account turned on installs the
  // wake helper and the last one turned off uninstalls it; on Windows the service schedules the wake
  // itself and no helper exists. Omitted = unchanged.
  wakeForWindowStartEnabled?: boolean;
}
// The machine's one wake helper. This reply reads `installed` or `notInstalled`; `daemon.status.read`
// reads `installed`, `turnedOff` (macOS, turned off in the system's login items) or `missing`.
type ProviderWakeHelperState =
  | { state: "installed" }
  | { state: "notInstalled"; reason: string }
  | { state: "turnedOff" }
  | { state: "missing" };
interface ProviderAccountUpdateResponse {
  account: ProviderAccount;
  // Present when this update moved `wakeForWindowStartEnabled`: whether the wake helper is installed
  // now, or why it could not be.
  wakeHelper?: ProviderWakeHelperState;
}
// NOT updatable, by omission from the request and enforced on write: `accountId` (immutable
// identity), `provider` (an account does not change vendor), `credentialHomePath` (rebinding a
// registration to a different home would silently re-point historical spend at other credentials),
// and `credentialGeneration` (daemon-owned, bumped only by the lifecycle transitions in I-023-2 —
// never by the person's edit, since a descriptive correction is not a credential event).
// `isDefault` is not updatable here either: it has its own verb, `provider.account.current.update`,
// whose partial-unique-index race semantics this verb must not duplicate.

// Removing the provider's current account hands its mark, in the write that begins the removal, to
// the provider's earliest-registered account left, which is published as `accountChanged`; with
// none left the provider has no account and no mark. After any removal, every unpinned running
// session of that provider standing on another account than the current one moves onto it, after
// the reply. If another operation holds the account, `provider.account.signInInFlight`
// leaves the registration and its home unchanged.
interface ProviderAccountDeleteRequest {
  accountId: ProviderAccountId;
}
interface ProviderAccountDeleteResponse {
  accountId: ProviderAccountId;
  removed: true;
}

// Makes this account its provider's CURRENT account, and that is the whole of the account switch
// (Spec-025 §Moving a session to another account). The current mark is the same mark the registry
// calls the default — one fact, the registry's word and the surface's word — and pressing it does
// two things in one act: new sessions on that provider start on this account, and EVERY RUNNING
// SESSION on that provider that is not PINNED to an account moves to it. Pinned means a saved agent
// definition or a workflow step set to a specific account; those stay where they are pinned.
//
// Claude Code switches between turns. It restarts the session's process on the new account's
// store or pasted token and resumes the conversation by id. An idle session moves immediately.
// A busy session finishes its turn on the previous account. The daemon never reads or copies
// a credential from the Claude Code store.
//
// Unpinned Codex sessions in each place share a service. Each affected service switches
// independently, including a previous build still serving sessions. It holds new model requests
// while outstanding answers finish, then changes its login with `account/login/start`. The daemon
// hands it the new account's tokens (`chatgptAuthTokens`) or API key (`apiKey`) in memory, without
// logging them or sending them to a renderer. Once Codex confirms the login, requests resume on
// the new account. During tool work the first model request after the tool returns uses the new
// account, even within the same turn.
//
// On every supported version, a running tool finishes once. Neither provider interrupts the
// conversation, copies it or sends `continue`. A newer switch replaces one waiting in the driver
// for that session on Claude Code or that service on Codex. No pending switch is written to the
// agent and the working line shows no waiting message.
//
// Each move settles on its own session with `agent.providerBinding.changed`
// (orchestration-payloads.md §Plan-013), `continuity: "inPlace"`: one faint collapsed row at the
// point of the move, `Switched all sessions to <name>` (the account as the Providers page lists
// it), opening to the account it came from, the account it went to and the time. A move that fails
// settles with `agent.providerBinding.changeFailed`, reason `accountUnavailable`: the session stays
// on the account it had — where the new login fails at the next request, the daemon hands the
// previous account back — and the transcript gains one system message naming the switch and the
// reason.
// If the new account cannot run `Reviewed`, the session moves with the rest and temporarily
// uses and displays `Ask`. Keep the saved `Reviewed` choice and restore it when available unless
// the person chose another level. Retry unknown availability quietly. Switching, starting and
// restoring a session add no capability warning. Explain a confirmed restriction when the person
// tries to select the unavailable level.
//
// NO PER-SESSION SWITCH VERB EXISTS. `agent.config.update` carries no account member
// (orchestration-payloads.md §Plan-013): one control setting one fact is what stops a session
// sitting on an account the provider surface says it is not on. Nothing here copies a credential or
// a conversation between homes, and the provider's own login in each home is left exactly as it is.
//
// REFUSES IN PLACE where the named account fails the fail-closed spawn validation
// (`provider.account.notFound`, `provider.account.credentialHome.unavailable`), or where its last
// limits read showed a dead login (Claude Code's read answering `rate_limits_available: false`)
// and the provider, asked again at the press through `Check now`'s read, still answers it dead
// (`provider.account.notAuthenticated`), or where that read cannot run then or fails, the last
// reading standing. The current mark does not move, no session moves, and the refusal carries
// that account's own remedy. If the provider could not confirm a previous sign-in stopped,
// `provider.account.signInInFlight` leaves the mark in place. During an active sign-in the default
// changes immediately. Once the sign-in releases the account, the daemon checks it again before
// moving sessions. If the account is still signed out, sessions stay put. A newer selection supersedes
// the waiting one. A registration with `makeDefault` follows the same rule.
interface ProviderAccountCurrentUpdateRequest {
  accountId: ProviderAccountId;
}
interface ProviderAccountCurrentUpdateResponse {
  account: ProviderAccount; // the account now current for its provider
  // These sessions are due to move. An empty list means the change reached no running session.
  // Each session's binding events report whether its move succeeded.
  movingSessions: Array<{
    sessionId: SessionId;
  }>;
}

// Signs out through the provider or deletes a pasted credential from the keychain.
// A refusal during sign-out or cleanup carries this request's data.fields.signOutOutcome.
// "unchanged" means the command did not change the login. "uncertain" means the result
// is unknown, including a keychain timeout with deletion still pending. "confirmed"
// means the login ended before a later step failed. Keep the provider's original code
// or the keychain's provider.account.credentialDestroyRefused and cause. The account
// feed can report a later confirmation or a different request's change.
// A sign-in, switch, session start, token replacement, reset or removal already using
// this account returns provider.account.signInInFlight before sign-out starts.
// The account keeps its identity, settings, conversations, imported memories and spend history.
// Earlier quota readings become stale when the generation advances. A failure stopping services
// after logout is reported after publishing the new health.
interface ProviderAccountCredentialHomeResetRequest {
  accountId: ProviderAccountId;
}
interface ProviderAccountCredentialHomeResetResponse {
  accountId: ProviderAccountId;
  credentialGeneration: number; // the post-reset generation; strictly greater than the pre-reset value
  healthState: ProviderAccountHealthState; // expected `reauthRequired` until the person authenticates
}

// `Check now`: the same limits read the background observer runs, taken at once when the account's
// last read is at least 60 seconds old and otherwise answered with that last read; the 60-second
// floor is the daemon's, so no surface runs a timer of its own.
interface ProviderAccountProbeRequest {
  accountId: ProviderAccountId;
}
interface ProviderAccountProbeResponse {
  outcome: "checked" | "busy" | "held" | "unanswered" | "unavailable";
  heldUntil?: string; // earliest next attempt when held
  accountId: ProviderAccountId;
  healthState: ProviderAccountHealthState;
  credentialGeneration: number; // the generation the probe observed; a later bump invalidates this reading
}

// The one-time memory import: copies the person's own ambient memory store — Claude Code's
// `~/.claude/projects/*/memory/`, Codex's `~/.codex/memories/` — into THIS account's credential home,
// once, on the person's press. On Claude Code it also copies the person's own agent notes,
// `~/.claude/agent-memory/<name>/`, into the daemon's one agent-memory folder
// (`~/.ai-sidekicks/agent-memory/<name>/`), never overwriting a file that is there, and counts them
// in the same figure; that folder is shared by every account because an agent's notes belong to the
// agent. The two homes are never joined, no symbolic link is followed out of a source folder, and a
// repeat call is refused `provider.account.memory.alreadyImported`, copying nothing. The outcome is also written to the account
// (`ProviderAccount.memoryImport`) and published as `accountChanged`.
// If the provider cannot confirm that sign-in stopped, the import returns
// `provider.account.signInInFlight` before copying anything.
interface ProviderAccountMemoryImportRequest {
  accountId: ProviderAccountId;
}
type ProviderAccountMemoryImportOutcome =
  | { outcome: "imported"; count: number; importedAt: string }
  | { outcome: "nothingToImport" };

// The per-turn projection names the account that paid, including work outside a session.
// A provider read covers all its accounts in one snapshot. Token counts use the reported total
// where available, else normalized input, cache reads, cache writes and output. Output already
// includes reasoning. The service sums committed micro-dollars before any display rounding.
interface ProviderAccountUsageListRequest {
  scope: { accountId: ProviderAccountId } | { provider: ProviderId };
  from?: string; // inclusive RFC 3339 instant, default first recorded turn
  to?: string; // exclusive RFC 3339 instant, default through now
  groupBy?: "day" | "model"; // absent gives a single row for the interval
}
interface ProviderAccountUsageSummary {
  accountId: ProviderAccountId;
  billingMode: BillingMode;
  tokens: number;
  costUsdMicros: number;
  todayTokens: number;
  todayCostUsdMicros: number;
  thisWeekTokens: number;
  thisWeekCostUsdMicros: number;
}
interface ProviderAccountUsageListResponse {
  // All totals use the requested interval. Today starts at local midnight, the week on Monday.
  accounts: ProviderAccountUsageSummary[];
  costUsdMicros: number;
  byBillingMode: Array<{ billingMode: BillingMode; costUsdMicros: number }>;
  todayTokens: number;
  todayCostUsdMicros: number;
  // Highest current share, excluding reset windows and older credentials. Resolve accountId
  // to the account's current label using the same registry reading that names the accounts.
  tightest: ProviderAccountUsageWindow | null;
  rows: Array<{
    day?: string; // local calendar day
    model?: string; // omitted on work with no reported model
    tokens: number;
    costUsdMicros: number | null; // null when a nonempty group has no priced request
  }>;
}

// Brokered interactive sign-in (ADR-026 D1; Spec-025 §Brokered interactive sign-in). The daemon
// constructs the invocation, spawns the provider's UNMODIFIED binary with this account's home
// pinned, and reads nothing the flow writes. What returns is what the provider emits for the PERSON
// to act on, plus an opaque daemon-minted attempt id. It is deliberately NOT a shell string: the
// request names only the account, or the provider for a new one, the daemon authors the invocation
// itself, and no client-supplied string is ever executed.
//
// SHAPE MIRRORS THE PROVIDER'S OWN, deliberately: the pinned Codex login-start returns either an
// authorization URL or a device code with its verification URL, and the pinned Claude flow prints a
// URL and accepts a pasted code. THE REQUEST NAMES THE ARM, `browser` or `deviceCode`, and the
// sign-in runs it. Naming none, a sign-in started at the machine runs the browser arm and one
// started from another device runs device code, the arm that needs no callback; another device
// naming `browser` is refused `provider.account.signInUnsupported`, because the browser arm calls
// back to this machine (Codex's `127.0.0.1:1455`), which that device cannot reach. A client that
// knows no browser reaches its person names `deviceCode`. A Codex sign-in runs
// `account/login/start {type: "chatgpt"}` on the browser arm and `{type: "chatgptDeviceCode"}` on
// device code. A Claude Code sign-in on device code opens no browser here and ends at its `Paste
// code here if prompted` prompt (https://code.claude.com/docs/en/authentication), which the broker
// reports as `signInCodeRequested` and the person answers with
// `provider.account.signInCode.submit`. A sign-in on an account registered with a pasted key or
// token is refused `provider.account.signInUnsupported` on either arm: pasting a new one replaces
// it. A start the provider itself refuses, such as Codex's device code on a server that has not
// turned it on, is refused `provider.unavailable` with the provider's words as
// `providerFailureDetail`, which the person reads under `Sign-in did not finish`. A provider arm
// emitting neither cannot be brokered and is refused
// `provider.account.signInUnsupported` rather than spawning a flow the person cannot finish.
// Starting sign-in can also return `provider.commandPath.notRunnable` if the configured command
// cannot run, or `provider.timeout` if the provider does not answer in time.
// A start on an account whose attempt is open asks the provider to cancel it, waits for it
// to settle and let go of the account, then starts a new attempt with a new code. The same
// holds where a browser start meets another account's open attempt
// holding the one callback port a provider's browser arm takes per machine (Codex's
// `127.0.0.1:1455`). If the provider cannot confirm the previous sign-in stopped, a new start
// needing the same account or browser callback returns `provider.account.signInInFlight`.
// If the provider finished first, that result stands. An attempt canceled
// by its replacement settles `signInCompleted` with outcome `failed` and no
// `failureReason`, so wherever it is drawn it reads `Sign-in did not finish` with `Sign in` still
// there. A start that meets a switch onto the account or its home's reset waits for that act to let
// go of the account, which the switch's landing or the reset's end bounds, then starts. A Codex
// browser start whose callback port is held by a program the app does not run fails as Codex
// refused it, `provider.unavailable` with Codex's words as its failure detail.
// `{accountId}` signs in an account already registered; `{provider}` adds one. The second arm mints
// the account id and its home, holds the attempt in memory, and inserts the row only once the
// health observation reports the provider's identity, its billing mode `unknown` (drawn `Billing
// not set`) until the person corrects it in place. A new account needs both a written
// challenge and an identified account. If the daemon cannot deliver the challenge, it stops
// the attempt. It signs out a new home where the provider launched before removing it.
// A finished login on a registered account always invalidates the previous credential's
// readings, even if the challenge was lost or the provider cannot identify the account.
type ProviderAccountSignInRequest =
  | { accountId: ProviderAccountId; arm?: ProviderSignInArm }
  | { provider: ProviderId; arm?: ProviderSignInArm };
type ProviderSignInArm = "browser" | "deviceCode";
interface ProviderAccountSignInResponse {
  attemptId: string; // opaque, daemon-minted, single-use; the correlation key for cancel and for completion
  verificationUri: string; // where the person completes the flow — the provider's own URL, verbatim
  userCode?: string; // present on a device-code arm; the person types it at `verificationUri`
  expiresAt?: string; // RFC 3339 UTC, where the provider bounds the attempt; null/absent = the provider published no bound. A whitelisted field (Spec-025 §Brokered interactive sign-in), admitted under the same parse-and-validate rule as the others: parsed to an RFC 3339 instant, required to be in the future and within the provider's documented attempt ceiling, and OMITTED rather than surfaced where it fails either test. It is a bound on an attempt, not provider state — it carries no OAuth, PKCE, or credential field.
  isBrowserOpenedByProvider: boolean; // true where the provider opened the address in a browser itself (Claude Code's browser arm): the client opens nothing, and still draws `Open the sign-in page` with the address
}

// The provider can finish just before Stop. While the broker is saving that result, it
// answers `settling` and the client awaits `signInCompleted`. A retry can recover a missed
// notification from the broker's bounded list of recent attempt IDs and outcomes. A client
// refreshes the account list on `notFound`. It never repeats a successful or unknown login
// automatically. A failed cancellation can return `provider.timeout` or `provider.unavailable`.
// Neither refusal confirms that the provider stopped the attempt.
interface ProviderAccountSignInAttemptCancelRequest {
  attemptId: string;
}
type ProviderAccountSignInAttemptCancelResponse =
  | { status: "canceled" }
  | { status: "settling" }
  | { status: "completed"; outcome: "succeeded" | "failed" | "expired" | "canceled" }
  | { status: "notFound" };

// The code a Claude Code sign-in page shows when the browser cannot reach Claude Code's local
// callback, sent after `signInCodeRequested`. It is written to that sign-in process's input and
// nowhere else. It is a one-time authorization code bound to that flow's own PKCE verifier in the
// provider's process, not credential material (I-023-10), and it is never logged, stored, evented or
// echoed. `notFound` answers an attempt that is not waiting for a code.
interface ProviderAccountSignInCodeSubmitRequest {
  attemptId: string;
  code: string;
}
interface ProviderAccountSignInCodeSubmitResponse {
  status: "submitted" | "notFound";
}

// Read-shaped live tail of registry changes for this machine (Plan-005 streaming primitive, the
// `session.event.subscribe` consumer shape). It carries a WIRE-ONLY notification and NEVER an
// `EventEnvelope`: the provider-account registry is un-evented by design (Spec-025 §State And Data
// Implications), because an account act on the machine's registry has no session to
// belong to and minting a session event type for it would put machine administration into a session's
// audit log. So no Spec-005 event type is minted here and the taxonomy census does not move.
//
// This is where a brokered sign-in's completion arrives. Ordering matches `mcp.subscribe`'s: a
// client opens the subscription BEFORE calling `provider.account.signIn`, so registration is live
// before the flow starts and a completion concurrent with the call arrives on the stream rather
// than falling between them. Re-observation is harmless — every notification is a re-entrant state
// update, not a delta. The request is `EmptyPayload`.
type ProviderAccountSubscribeStream = AsyncIterable<ProviderAccountNotification>;

type ProviderAccountNotification =
  | { kind: "accountChanged"; account: ProviderAccount } // registered, corrected, default moved (by a press or by the current account's removal), or a stored reading rewritten by ANY of its writers
  | { kind: "accountRemoved"; accountId: ProviderAccountId }
  // Correlated on `attemptId`. `succeeded` means the provider finished, identified the account
  // and the daemon recorded that observation. Clients read current readiness from the registry.
  // The daemon publishes `accountChanged` for the written row before `signInCompleted`.
  // `failureReason` is message text shown to the person under `Sign-in did not
  // finish`: the provider's own reason where its flow reported one (Codex's completion `error`,
  // the last line Claude Code wrote to its error stream), cut to the cap, else the daemon's. Every
  // address, code, token, credential and path in it is replaced before it leaves the daemon.
  // `expired` carries none: the
  // provider's code or the attempt's own bound ran out, and the sign-in card reads
  // `Code expired · Sign in again`. An attempt a newer start replaced settles `failed` with no
  // `failureReason`; the person's own `Cancel` settles `canceled`.
  // The fifth field the broker may emit (Spec-025 §Brokered interactive sign-in): the provider is
  // waiting for the code its sign-in page shows. A typed state the broker reads from Claude Code's
  // paste prompt, never the prompt's text; the sign-in card then shows
  // `Paste the code the sign-in page shows` with `Finish sign-in`.
  | { kind: "signInCodeRequested"; attemptId: string }
  | {
      kind: "signInCompleted";
      attemptId: string;
      accountId: ProviderAccountId;
      outcome: "succeeded" | "failed" | "expired" | "canceled";
      failureReason?: string;
    }
  // The outer `accountId` is the ROUTING key and `window.accountId` is part of the reading itself.
  // Both are carried deliberately — the list reply's `usageWindows` entries carry the same member, so
  // a live update and a snapshot row key alike — and they MUST be EQUAL. A notification whose reading
  // names a different account than its routing key is not a routable update in either direction: a
  // consumer keying off the outer member files the reading under an account it does not describe, and
  // one keying off the inner member ignores the routing the daemon performed. Enforced at the parse
  // boundary rather than left to each consumer to re-check, and refused against `window.accountId`,
  // which is the half that contradicts the envelope it arrived in.
  | {
      kind: "usageWindowUpdated";
      accountId: ProviderAccountId;
      window: ProviderAccountUsageWindow;
    };

// The newest quota reading for one `(accountId, limitId, windowMins)` key — the wire mirror of
// `provider_account_usage_windows` (Spec-025 §Per-limit provider quota).
//
// `limitId` with `windowMins` IS THE KEY: the pinned Claude surface publishes several limits at once
// of which more than one share a 10080-minute window, so a `(account, windowMins)` key silently
// collapses them and the survivor depends on arrival order; and one Codex limit identifier publishes
// up to two windows at once (its primary and secondary), so a `(account, limitId)` key keeps only
// one of them. A reading naming no limit takes the reserved id `default`, so a provider publishing
// one window needs no special case and the single-window shape stays valid as the degenerate case.
//
// WHERE EACH LEG'S `limitId` COMES FROM. On the Claude leg the windows are read from the
// `get_usage` reply's `limits[]` list, and a `limitId` is that entry's kind together with the model
// display name where the entry is scoped to a model — one model's weekly window is a different
// limit from another's and from the account-wide weekly window over the same length. A scoped
// `limitId` is the kind, a colon, then the display name (`weekly_scoped:Opus`). The FLAT
// per-model keys beside that list answer null and are NEVER read: a design keyed on them renders an
// empty per-model window for an account with real per-model usage. On the Codex leg the windows are
// the keys of the reply's `rateLimitsByLimitId` map, which are the provider's own metered ids.
//
// `windowMins` IS WHAT NAMES THE WINDOW, and its POSITION in the provider's reply never is. A Codex
// limit id carries a primary and a secondary window and the provider has moved a given window
// between those slots, so a surface that read the primary slot as "the short window" would relabel
// every bar the day that moved. Key on the id; label from the length. A window Codex sends with no
// length carries no `windowMins` and is named by `label` in its place: `Usage` for a primary slot,
// `Secondary usage` for a secondary one, as Codex's own app draws it; no length is inferred from
// the plan.
//
// COMPLETENESS RIDES `source`, and the prune rule turns on it. A `probe`-source reading set is the
// account's WHOLE standing and replaces the stored set for that account; a `run`-source reading is
// the provider's own sparse push and is merged into it, pruning no window it does not name. Without
// the distinction one sparse push would delete every window it happened not to mention. On the
// event the mark is `usage.rateLimit.updated`'s `wholeSet`, the keys of every window the read
// named; a stored window's `source` is `probe` where its reading carried that mark and `run` where
// it did not.
interface ProviderAccountUsageWindow {
  // Which account this window describes. Required, and NOT inferable from position: the read
  // returns one flat array across every registered account, and two accounts of one provider can
  // publish the same `limitId`, so without this a reconnecting client cannot associate a durable
  // window with its account and would be free to render one account's quota under another's name.
  // The live `usageWindowUpdated` notification already carries it; the snapshot carries the same
  // member so both paths key alike.
  accountId: ProviderAccountId;
  limitId: string; // untrusted provider-adjacent string, `FreeFormText<MAX>`-bounded; NOT a closed union — the provider's limit vocabulary is open and versioned
  windowMins?: number; // absent where the provider sent no length; `label` then names the window
  label?: string; // the provider's own display label where it publishes one, or the name a window with no length is drawn by, which keys it in the length's place; never parsed
  usedPercent: number; // NOT clamped to 100 on the wire: a provider may report over-consumption against a soft limit and clamping would misreport it. Renderers clamp for display.
  resetsAt?: string; // RFC 3339 UTC where the provider supplies it; absent = unknown, never "now" and never "never"
  observedAt: string; // RFC 3339 UTC. THE ORDERING KEY: newest `observedAt` wins per `(accountId, limitId, windowMins)`, and `source` breaks ONLY exact ties. Ordering by arrival, or by preferring one source, would let a stale reading mask real consumption. It is ALSO the read time the surface renders beside the figure: a percentage with no read time invites a reader to plan against a number that on an idle account will be hours old.
  observedCredentialGeneration: number; // Readings from a generation before sign-out are stale.
  source: "probe" | "run"; // the deliberate limits read, or the account-scoped quota event from real traffic. The background observer performs THE SAME limits read on its cadence (Spec-025 §Credential-home health observation), so a reading it took is recorded as `probe`: it is another caller of one read, not another provenance — and so is the turn-end read the daemon sends to a live Claude process, which is the same read asked of a process that already exists. The Codex leg's rolling push with a turn is the `run` value. The two values also differ in COMPLETENESS, which is what the prune rule turns on — a `probe` reading describes the account's whole standing and replaces the stored set, while a `run` reading is the provider's own sparse push and is merged into it, pruning nothing it does not name.
}
```

**Provider readiness.** `provider.account.list` answers the registry question and the admissibility question in one reply, because a client that had to ask them separately would be free to combine them differently from admission. `readiness` is a **derivation**, not a stored second opinion: resolve the provider's default account, then report that account's stored health verbatim, with the `noAccount` arm standing in where the provider has no account. No client re-derives it from `accounts` — a surface that recomputes readiness from account fields is the defect this member exists to remove, since the recomputed answer is the one nothing enforces. `authenticated` is a statement about the last observation and not a grant: a run bound to an `authenticated`-reading account still refuses at spawn if the home has since been signed out, and `indeterminate` is rendered as undetermined rather than as a sign-in failure.

**Run-start selection.** The daemon uses the account pinned by the saved agent definition or workflow step. Without a pin it uses the provider's current account. Only the daemon sets `admittedProviderAccountId` on the run's admission record. Clients cannot override it. The driver receives `providerAccountId` at creation and resume ([Spec-004 §Interfaces And Contracts](../../specs/004-provider-driver-contract-and-capabilities.md#interfaces-and-contracts)). Resume uses the session's last bound account even if the default has since changed.

**Switching a live session.** The Providers page uses `provider.account.current.update`. Pinned sessions stay on their account. Unpinned sessions move between turns on Claude Code and between model requests on Codex, as described above. The session inspector shows the session's account. Neither the inspector nor `agent.config.update` offers a per-session account switch.

**Usage across a switch.** Each model request belongs to the account that started it, even when usage arrives later. A Codex turn can contain requests on both accounts. Neither the run's admission stamp nor the current account alone establishes how much each account consumed. The switch reply reports no usage breakdown.

**The one-time memory import is `provider.account.memory.import`.** Each account row offers to copy the person's own ambient memory store into THAT account's credential home, once, on a press: after it the row reads how many were copied and when, and an account with nothing to copy settles into saying so and offers the press no more. The two homes are never joined, and the copy is the person's act rather than a background sweep. Its request is `ProviderAccountMemoryImportRequest` and its reply `ProviderAccountMemoryImportOutcome` above, the same outcome it records as `ProviderAccount.memoryImport`.

**The provider's own standing rules are `provider.standingRule.list` and `provider.standingRule.revoke`.** Each provider keeps rules of its own that allow or refuse a command on this machine; they are read from and revoked in the provider's own files, the same files the session inspector's `approval.rule.list` and `approval.rule.revoke` read for one session, so one rule has one place: the provider's. Both are machine-wide, needing no session, because a machine-wide page cannot use the driver's session reads (`provider.mode.list`, `provider.command.list`), which need an active session.

```ts
// provider.standingRule.list — one row per rule, in the provider's own words, read from every
// account home and every attached project: on Codex the `.rules` files of the system rule folder,
// under each account home and in each trusted project's `.codex/rules/` (loaded only once the
// project is trusted); on Claude Code the `permissions` of the administrator's managed settings, of
// the person's own user-level settings file, which every account's sessions load and which is read
// once, and of each project's project and project-local settings files. A rule of the system folder
// or the managed settings holds for every account and project, so it is listed once with no scope.
// A provider holding none answers an empty list, which the page reads as saying so. Its request is
// `ProviderRequest`, the provider whose rules are listed.
interface ProviderStandingRuleListResponse {
  provider: ProviderId;
  rules: Array<{
    ruleId: string; // daemon-minted from the rule's place, its file, its scope, its decision and its text, so one file path in two places names two rules
    scope?: // absent for a rule of the system folder or the managed settings
      | { kind: "personHome" } // the person's own home, whose settings every account's sessions load
      | { kind: "accountHome"; accountId: ProviderAccountId }
      | { kind: "project"; repoMountId: RepoMountId };
    place?: Place; // where the file is, its path in that place's form; absent on a computer without a WSL 2 distribution
    sourcePath: string; // the file it came from; display-only data, never a capability
    decision: string; // the provider's own word for what the rule does: the name of Claude Code's list (`allow`, `deny` or `ask`), or the word a Codex rule file writes, such as `allow`, `prompt` or `forbidden`
    text: string; // the rule as the provider's file spells it
  }>;
}

// provider.standingRule.revoke — removes the rule where the provider keeps it, and the provider
// follows the change as it does on its own: Claude Code from its next tool call, and Codex in each
// conversation it loads after the change, a loaded Codex conversation keeping the rules it loaded
// with, which is Codex's own behavior. The daemon adds nothing over the provider's rules: no copy,
// no hash. A rule the daemon never edits, the administrator's managed settings or the system rule
// folder, is refused `provider.standingRule.uneditable`; a removal that would leave the file one the
// provider refuses to load, or one still making the rule, is refused
// `provider.standingRule.revokeRefused`; both write nothing.
interface ProviderStandingRuleRevokeRequest {
  provider: ProviderId;
  ruleId: string;
}
interface ProviderStandingRuleRevokeResponse {
  ruleId: string;
  outcome: "revoked" | "alreadyAbsent"; // alreadyAbsent: the file no longer held it
}
```
