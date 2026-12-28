# Greenfield Vision

## Table Of Contents

- [Thesis](#thesis)
- [Product Goal](#product-goal)
- [The Remote Control Model](#the-remote-control-model)
- [What Every Device Shows](#what-every-device-shows)
- [What Every Device Can Do](#what-every-device-can-do)
- [Remote Control Invariants](#remote-control-invariants)
- [Core Reframe](#core-reframe)
- [Architectural Position](#architectural-position)
- [Top-Level Architecture](#top-level-architecture)
- [1. Desktop Main Process](#1-desktop-main-process)
- [2. Desktop UI (Desktop Renderer)](#2-desktop-ui-desktop-renderer)
- [3. Local Runtime Daemon](#3-local-runtime-daemon)
- [4. Control Plane](#4-control-plane)
- [5. Session Engine](#5-session-engine)
- [6. Provider Drivers](#6-provider-drivers)
- [7. Git Engine](#7-git-engine)
- [8. Client SDK](#8-client-sdk)
- [Core Domain Model](#core-domain-model)
- [Critical Design Choices](#critical-design-choices)
- [Runtime Placement Vs Remote Control](#runtime-placement-vs-remote-control)
- [Provider Drivers And The Run Model](#provider-drivers-and-the-run-model)
- [Files Vs Database](#files-vs-database)
- [Agent Chat Vs Workflow Engine](#agent-chat-vs-workflow-engine)
- [Visibility Vs Provider Limits](#visibility-vs-provider-limits)
- [Technology Position](#technology-position)
- [Keep](#keep)
- [Change](#change)
- [Add](#add)
- [Signature Features And Their Correct Implementation](#signature-features-and-their-correct-implementation)
- [1. Remote Control And Linked Devices](#1-remote-control-and-linked-devices)
- [2. Multi-Agent Chat](#2-multi-agent-chat)
- [3. Queue, Steer, Pause, Resume](#3-queue-steer-pause-resume)
- [4. Repo Attach And Gitflow](#4-repo-attach-and-gitflow)
- [5. Visibility](#5-visibility)
- [Suggested Greenfield Stack](#suggested-greenfield-stack)
- [Build Order](#build-order)
- [CLI Delivery Path](#cli-delivery-path)
- [Architecture Cross-References](#architecture-cross-references)
- [Strategic Conclusion](#strategic-conclusion)

## Thesis

This product is an agent operating system for software work.

The architecture must be built on a small set of strong primitives rather than on a loose union of benchmark-product features.

## Product Goal

Build the best environment for:

- agentic orchestrations and workflows
- one user with one agent
- one user with multiple agents
- Codex and Claude support first
- pause, resume, steer, queue, and intervene during execution
- attaching repositories so agents can work with proper Gitflow and clear diffs
- full visibility into what agents are doing, thinking, saying, and calling
- reaching a live session from any of your devices — phone, laptop, second desktop — with everything the desktop can do

This is the defining requirement:

- a session must be reachable from any device the user has linked, with shared state and live history, without breaking the runtime model
- a device must be able to attach to a live session, chat in it, and drive every agent running on the machine that executes the work

That means the session cannot be designed as a window onto one process. The session is the durable object; a device is a view onto it.

## The Remote Control Model

One user, many linked devices, one machine executing. The session is a durable agentic workspace with its conversation and history — never a mirrored screen or a forwarded keyboard. The shared object is the conversation, the activity, and the work product.

A session begins on the machine that executes it. Linking a second device changes where the user is sitting, not the runtime model: the device, linked to the same account, opens the session on the machine that holds it, catches up on session history from that machine, and drives the session through the same typed contracts the desktop uses.

### What Every Device Shows

- the full working conversation — every prompt, agent reply, and typed message
- the actual work product — file changes, diffs, plans, and artifacts as they are produced, rendered in the transcript and reviewable inline
- agent activity as it unfolds — runs starting, commands executing, outputs streaming, subagent fan-outs — identically on every device
- device presence — which of the user's linked devices are online, and whether the executing machine is reachable
- history catch-up for a device that joins late, backfilled from the executing machine's event log (per-daemon logs are the V1 event-sourcing scope)

### What Every Device Can Do

Every linked device can do everything the desktop can, bounded only by the session's approval policies:

- type into the session — feedback, direction, correction
- steer agents through conversation — redirect mid-task, question plans, queue follow-ups
- queue prompts while an agent is mid-run
- start runs and orchestrations — including multi-agent workflows with autonomous subagent dispatch — on the machine that executes the session, under the user's own provider account
- approve or refuse what an agent asks to do, read the diff, and use the terminal

### Remote Control Invariants

- provider-agnostic: agents keep full native capability — orchestration, autonomous subagent dispatch, tool use — regardless of provider; capabilities are normalized where providers match and honestly surfaced where they differ
- credentials never travel: every agent works under the user's own provider account, with credentials that never leave the machine
- the relay is a courier, not a reader: session content — messages, events, artifacts — is end-to-end encrypted between the user's own devices and their executing machine, so the hosted service never sees readable content (the control plane keeps only each device's connected state and last-seen time, which carry no content)
- agent activation is by addressing: the session's lead answers the person, and any other agent acts when named or dispatched — never by interjecting unbidden
- no screen mirroring, no keyboard forwarding: every surface a device drives is a typed session event, and remote terminal control rides the same E2E channel and exclusive write-lease as a local write

## Core Reframe

The first-class object is not `agent`. It is `session`.

A session contains:

- the user
- devices
- agents
- runs
- workspaces
- approvals
- artifacts

"Two agents talking," "one user chatting with one agent," and "workflow orchestration" must all be different views over the same session and event model.

## Architectural Position

The target system is a distributed runtime: each session lives in a runtime daemon on a computer the person runs, and every device they carry is a view onto it.

That implies this split:

- the session lives in the runtime daemon, and its agents work under the person's own provider accounts
- the device registry and the relay must live in a hosted or self-hosted control plane, which keeps no session record
- the event model must unify chat, orchestration, git activity, approvals, and interventions
- providers must be adapters into the runtime, not the center of the product

## Top-Level Architecture

### 1. Desktop Main Process

Electron main and preload only:

- windowing
- native dialogs
- notifications
- auto-updates
- daemon supervision

This layer must be thin.

### 2. Desktop UI (Desktop Renderer)

React plus Vite renderer (referred to as "Desktop Renderer" in [Container Architecture](./architecture/container-architecture.md)):

- session views
- orchestration views
- repo and diff views
- approvals
- live device presence
- workflow authoring
- agent and run inspection

Expo is not the right default for a desktop-first product.

### 3. Local Runtime Daemon

Runs on each user machine and owns:

- local provider processes
- git and worktrees
- terminal sessions
- attachments
- repo mounts
- tool execution
- local persistence

This is the machine-local execution authority.

### 4. Control Plane

Hosted or self-hosted service for:

- auth
- the device directory
- each device's connected state and last-seen time, read from its relay connection
- the encrypted relay
- notifications
- shared metadata

It does not need to execute code. It coordinates the user's devices and their machines.

### 5. Session Engine

The session engine, provider drivers, and git engine are internal responsibilities of the Local Runtime Daemon (see [Container Architecture](./architecture/container-architecture.md)), not standalone containers.

An event-sourced engine where everything important is an event:

- message sent
- run started
- run paused
- run resumed
- run steered
- tool call started
- tool call completed
- approval requested
- approval resolved
- diff produced
- device attached
- device detached

This gives rebuildable state, auditability, and determinism.

V1 scopes event-sourcing to per-daemon local event logs — each daemon owns its own authoritative log, and events reach the user's other devices over each device's end-to-end channel, straight across the network where the two can reach each other and via the relay otherwise, per [ADR-008](./decisions/008-default-transports-and-relay-boundaries.md) and [ADR-010](./decisions/010-tokens-passkeys-and-the-remote-channel.md). See [ADR-016: Shared Event-Sourcing Scope](./decisions/016-shared-event-sourcing-scope.md).

### 6. Provider Drivers

Provider integrations must live behind explicit drivers:

- `claude-driver`
- `codex-driver`

Each driver registers under an open provider id with a descriptor of its fixed facts, which every screen reads, and no code outside a driver and its one registration point branches on which provider it is. A further provider joins only through the provider-admission contract in [Spec-004](./specs/004-provider-driver-contract-and-capabilities.md).

The product should not be architected as wrappers around provider CLIs. The drivers are how a run reaches a provider; the conceptual center is the session and its `Run` state machine.

### 7. Git Engine

The git layer must own:

- repo attach
- clone
- worktree create and remove
- branch strategy
- diff attribution
- PR preparation
- merge policy hooks

The default coding mode must be worktree-first, not direct mutation on the main checkout.

### 8. Client SDK

The CLI and desktop app must share a typed client SDK.

That keeps the daemon honest and prevents the desktop app from becoming the only real client.

## Core Domain Model

The core entities must be:

- `Session`
- `User`
- `Machine`
- `Agent`
- `Run`
- `QueueItem`
- `Intervention`
- `Approval`
- `RepoMount`
- `Workspace`
- `Worktree`
- `Device`
- `Presence`

If these are modeled cleanly, most major features become straightforward instead of ad hoc.

## Critical Design Choices

### Runtime Placement Vs Remote Control

- A purely local runtime is simpler.
- Reaching it from anywhere is harder.
- The right synthesis is a runtime daemon on a computer the person runs, plus a device directory, device presence, and an encrypted relay.

### Provider Drivers And The Run Model

- The product owns its `Run` state machine, and each provider driver maps Claude Code or Codex into it through that provider's own features.
- The product builds no first-party agent runtime and no provider marketplace; a later provider is admitted through [Spec-004](./specs/004-provider-driver-contract-and-capabilities.md)'s provider-admission contract.

### Files Vs Database

- JSON files are fine for prototypes.
- This product needs queryable history, projections, rebuilds, and permissions.
- The right local persistence choice is SQLite.

### Agent Chat Vs Workflow Engine

- If separated, the product becomes fragmented.
- The right synthesis is to model both as runs over the same session graph: a workflow's multi-agent step runs a lead and its helpers in the run's session through the same orchestration path a chat uses.

### Visibility Vs Provider Limits

- You will not always get raw chain-of-thought from providers.
- Do not promise unrestricted internal reasoning visibility.
- Instead model reasoning summaries, state transitions, tool intent, and execution traces as first-class concepts.

## Technology Position

### Keep

- Rust for the service, the CLI, the contracts' source and the control plane
- TypeScript with React 19 for Electron and the renderer
- Electron for the desktop app
- `serde` with `garde` in Rust, and generated Ajv checks across boundaries

### Change

- Use React plus Vite for the desktop renderer instead of Expo
- Use SQLite as the source of truth for local state
- Use local IPC as the primary desktop and CLI transport
- Treat WebSocket as an adapter, not the center of the design

### Add

Every technology below ships in V1; the feature list is [ADR-014: V1 Feature Scope Definition](./decisions/014-v1-feature-scope-definition.md).

| Technology | Package | Purpose |
| --- | --- | --- |
| PASETO v4 | `pasetors`, in the daemon and the control plane | Internal auth tokens — see [ADR-010 §PASETO v4 Implementation Library](./decisions/010-tokens-passkeys-and-the-remote-channel.md#paseto-v4-implementation-library) |
| WebAuthn | `@simplewebauthn/server` (relying-party verification on the control plane's Worker, and on each machine, run on `rquickjs`, which verifies the statements a passkey signs in the account's chain) | Passkeys: the web client and the iPhone app create them and sign in with them, the relay's sign-in page signs a machine in with one, and a passkey lets a new phone or browser link itself. The desktop app carries no WebAuthn; the machine's background service signs it in to the hosted account through the browser, from Settings › Devices' `Sign in` or `sidekicks account login`, and each device's own key is kept as [ADR-010 §Identity Key Storage](./decisions/010-tokens-passkeys-and-the-remote-channel.md#identity-key-storage) records. |
| Relay channel | `snow` built with `ring-accelerated` on the machine; on each device the channel package's own `KK` handshake and transport, written from Noise revision 34 on WebCrypto's X25519, AES-GCM, SHA-256 and HKDF, with `@noble/ciphers` 2.4.0 for ChaChaPoly, recorded in [Plan-025](./plans/025-remote-control.md) Phase 3 | One channel per device and machine on `Noise_KK_25519_AESGCM_SHA256`, offered first, or `Noise_KK_25519_ChaChaPoly_SHA256`, second, with a fresh handshake on every connection and every 10 minutes; the relay forwards ciphertext only ([ADR-010](./decisions/010-tokens-passkeys-and-the-remote-channel.md)). |
| Direct path | The daemon uses the `str0m` fork with `aws-lc-rs`, `mdns-sd`, `crab_nat` and `igd-next`. Browsers and web views use `RTCPeerConnection`. The daemon and Compose relay share `stun-types` for public-address discovery. [`Cargo.toml`](../Cargo.toml) pins the fork and [`Cargo.lock`](../Cargo.lock) records the resolved versions. See [Plan-025](./plans/025-remote-control.md) Phase 9. | A device's sealed channel rides a WebRTC data channel straight to the machine wherever the two can reach each other, and the relay otherwise ([ADR-008](./decisions/008-default-transports-and-relay-boundaries.md)). |
| Control plane API | `axum` on `worker` | The control plane's HTTP routes, per [ADR-013](./decisions/013-control-plane-api.md) |
| Cedar | `cedar-policy` | Approval policy engine. The built-in rules are `.cedar` files in the service's own source, compiled into the service with it, changed only by an app update and evaluated in-process by the native authorizer, per [ADR-012](./decisions/012-cedar-approval-policy-engine.md). |
| Terminal | `alacritty_terminal` in the daemon's `sidekicks-terminal`, the PTY inside the daemon on every operating system per [ADR-018](./decisions/018-windows-v1-tier-and-pty-in-the-daemon.md); `@xterm/xterm` (own React wrapper — no published wrapper is adopted, per Desktop App Implementation Notes §Console Libraries) | Terminal multiplexing inside Desktop GUI (ADR-014 V1 Feature 12); which of the person's devices may type into a shell is Spec-002's per-shell device control lease |
| Push notifications | `web-push-native` (Web Push encryption, on the machine), `hpke` with X-Wing, and on the relay the VAPID and APNs requests signed through WebCrypto | A push to a device with no live connection: the machine decides per device and seals the notice to the device's push key (HPKE with X-Wing; RFC 8291 for Web Push), and the relay adds only the person's own APNs or VAPID credentials, per [Spec-017 §Cross-Device Delivery](./specs/017-notifications-and-attention-model.md#cross-device-delivery). |

## Signature Features And Their Correct Implementation

### 1. Remote Control And Linked Devices

This is the highest-value differentiator.

Linking a device must create:

- a device record with its own identity key
- a relay route to the machine executing the session

A linked device must be able to:

- attach to the live session and read its full history
- chat directly in the same active session
- steer, stop, and approve every run on the executing machine
- read the diff and use the terminal

Revocation must be as easy as linking: removing a device ends its relay route and its session access immediately.

### 2. Multi-Agent Chat

This must not be implemented as raw transcript forwarding between models.

Instead, link each child run to the run that started it, with:

- the session's spend limit and each run's token limit
- stop conditions
- approvals

### 3. Queue, Steer, Pause, Resume

This must be real runtime behavior, not a UI illusion.

- Queue must be daemon-backed.
- Steer must be modeled as an intervention against an active run.
- Pause must be a runtime state, not just a delay in draining queued messages.
- Resume must continue from persisted run state, not just re-read the thread.

### 4. Repo Attach And Gitflow

A session in a project works in one of two places:

- a worktree of its own
- the checkout the project already has

There is no disposable copy and no read-only place: how much a session may change is its permission level. The system must default to a new worktree for a project session.

### 5. Visibility

The transcript must show:

- message
- tool
- approval
- diff
- subtask
- blocked
- paused
- resumed
- finished

Diff attribution must be per run, with an explicit fallback path only when provider-level attribution is impossible.

## Suggested Greenfield Stack

- Daemon: Rust on `tokio`
- Renderer: React, Vite
- Desktop app: Electron
- Local DB: SQLite
- Query layer: `rusqlite`
- Logging: `tracing`
- Validation: `serde` + `garde`, with generated Ajv checks in TypeScript
- IPC: Unix socket on macOS/Linux, named pipe on Windows
- Control plane: Rust, `axum` on `worker`, the account's data in SQLite inside the relay

## Build Order

1. Build the session and event model.
2. Build the local daemon and SQLite schema.
3. Build the CLI as the first shipped client against the typed client SDK and local daemon contract.
4. Add Codex and Claude drivers with normalized run events.
5. Add repo mounts, worktrees, and diff attribution.
6. Build the Electron desktop app, its main process and its UI, as the second client over the same typed client SDK and daemon contract.
7. Add the control plane for auth, the device directory, and relay.
8. Add workflows and multi-agent orchestration on top of the same session model.

## CLI Delivery Path

- The CLI is the first client delivery track for the product.
- The CLI must prove the typed client SDK, daemon handshake, local IPC, session control, run control, and repo-bound execution flows before desktop-specific UX is treated as the primary path.
- The desktop app is a richer client over the same contracts, not a replacement transport or separate execution path.

## Architecture Cross-References

For details beyond this vision document, see:

- **Authentication and tokens:** [Security Architecture](./architecture/security-architecture.md) (three-tier auth: local socket, PASETO v4 control plane, the Noise relay channel), [ADR-010](./decisions/010-tokens-passkeys-and-the-remote-channel.md)
- **Deployment topologies:** [Deployment Topology](./architecture/deployment-topology.md) (4 topologies: single-device local, the Workers relay, the Compose relay, relay-assisted remote access)
- **Rate limiting:** [Spec-019](./specs/019-rate-limiting-policy.md), [Deployment Topology](./architecture/deployment-topology.md) (one counter over the account's `counted_requests` table, in the account object on the Workers relay and in the account's SQLite file on the Compose relay)
- **Relay scaling:** [Deployment Topology](./architecture/deployment-topology.md) (one account object for the account's data and one forwarding object per machine for its channels; Cloudflare publishes a 1,000 rps per-DO soft cap, and each forwarding object's sustained budget is 400 requests a second, 2.5× under it; a pre-launch load test of one account with two machines and three devices validates it)
- **Deleting and exporting data:** [Spec-020](./specs/020-data-retention-export-and-deletion.md) (deletion with SQLite's `secure_delete`, data export, purge lifecycle)

## Strategic Conclusion

If a session must be reachable from every device its owner carries while it lives in a runtime daemon on a computer they run, then this system is not just an agent runner.

It is a distributed runtime: runtime daemons that hold the sessions, and remote views onto them.

Reaching an agent from a phone is not novel on its own: several cloud-hosted agent platforms ship a mobile client. What remains unoccupied is the conjunction this architecture is built around — agents working under the person's own provider accounts, a phone that can do everything the desktop can rather than a read-only status view, a real policy engine governing steering and dispatch, and an encrypted relay that carries the session without being able to read it. The products with good mobile clients host the session in their own cloud; the products whose session lives on a computer you run give you no way to reach it from anywhere else. Holding both at once is the position, and every architectural choice in this document exists to hold it.

If the architecture is built around that truth from the beginning, it will establish the correct foundation for a runtime people can actually live in.

If reach is treated as a later add-on, the design will collapse under its own inconsistencies.
