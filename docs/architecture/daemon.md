# Daemon Architecture

## Purpose

Define the internal components owned by the machine-local execution daemon, the Local Runtime Daemon.

## Scope

This document covers execution, orchestration, persistence, and local control components owned by the Local Runtime Daemon.

## Context

The Local Runtime Daemon is the local execution kernel. It must own the parts of the product that touch provider sessions, repositories, tools, terminals, and recovery state.

## Responsibilities

- host the session engine and local scheduling logic
- manage provider drivers, and re-read what each provider can do when its command path changes, when the person presses `Check again`, when a provider process starts, and when a model catalog goes stale
- manage repo mounts, workspaces, worktrees, and git actions
- execute tools and terminals within local trust policy
- persist local events, receipts, projections, and runtime bindings
- expose the local control surface used by the desktop app and CLI
- sign the machine in to the hosted account itself, while it serves and with nothing stopped: a browser sign-in by authorization code with PKCE, PAR and DPoP, whose callback a one-time `127.0.0.1` listener takes, started by the desktop or the CLI through `account.signIn`; sign it out through `account.signOut`; register it with the Control Plane over its HTTP routes, keep the account's statement chain in step, and keep one outbound relay connection while the service runs, carrying each linked device's channel as sealed Noise messages that hold the frames of the one frame codec, and move a device's channel onto a WebRTC data channel straight between the two wherever they can reach each other — per ADR-013, [ADR-008](../decisions/008-default-transports-and-relay-boundaries.md) and [Spec-027](../specs/027-remote-control.md)
- authenticate to the Control Plane using short-lived PASETO v4 tokens presented with a proof from the machine's own DPoP key

## Component Boundaries

| Component | Responsibility |
| --- | --- |
| `Local Session Engine` | Applies commands, emits canonical events, owns run and queue semantics, and maintains session-scoped projections for the local machine. |
| `Provider Driver Manager` | Creates, resumes, interrupts, and closes provider-backed execution sessions through normalized driver contracts. |
| `Git Engine` | Owns repo attach, worktree lifecycle, branch strategy, diff generation, and PR preparation. |
| `Workspace Service` | Resolves execution roots, file access policy, attachments, and local filesystem context. |
| `Tool And Terminal Service` | Runs shell commands, terminal sessions, and local tools under policy control. The terminal is `sidekicks-terminal` in the daemon on every system (on macOS and Linux started through `sidekicks_platforms::start_terminal`, on Windows through `alacritty_terminal`'s ConPTY) (see §PTY Backend Strategy). |
| `Local Persistence Layer` | Stores canonical local event log, command receipts, runtime bindings, projections, and recovery metadata. All SQLite writes go through one writer thread that owns the write connection, fed by a bounded channel, on `rusqlite` (bundled SQLite), per [Spec-013 §Writer Concurrency](../specs/013-persistence-and-recovery.md#writer-concurrency); the V1 driver pin is `rusqlite` **0.40.2** with `bundled` (per [ADR-021](../decisions/021-v1-toolchain-selection.md) and [Spec-013 §Driver Pin](../specs/013-persistence-and-recovery.md#driver-pin)). |
| `Local IPC Gateway` | Exposes stable local control APIs to the desktop app's client helper and to CLI clients. Main and the renderer reach them only through the client helper. |
| `Control-Plane Adapter` | Signs the machine in and registers it under its own id and owning user, keeps the account's statement chain in step and verifies it, holds the machine's one outbound relay connection, holds each direct peer (`str0m`, its candidates, a router's port mapping while the device is away) and the cut-over that moves a channel between the two carriers, and ends each linked device's Noise channel: the method proxy through which a device drives this machine. Nothing above the carrier knows which one a channel is on. It sends the control plane the push notices it has sealed for each device. |

## Implementation Home

- Primary implementation root: the daemon's crates under `crates/`, the program at `crates/sidekicks-daemon/`
- Shared contracts consumed here: `crates/sidekicks-contracts/` (its generated TypeScript in `crates/sidekicks-contracts/js/`)
- The daemon client its local clients use: `crates/sidekicks-client/` (its addon crate `crates/sidekicks-client-addon/` and that addon's Node-API package `crates/sidekicks-client-addon/js/`)

## PTY Backend Strategy

Per [ADR-018](../decisions/018-windows-v1-tier-and-pty-in-the-daemon.md), the terminal is `sidekicks-terminal` in the daemon on every system (on macOS and Linux started through `sidekicks_platforms::start_terminal`, on Windows through `alacritty_terminal`'s ConPTY): one in-process implementation, with no child process and no protocol of its own. The cost is that a native ConPTY crash takes the daemon down. Implementation detail (crate structure, test matrix) lives in [Plan-021](../plans/021-terminal.md).

## Data Flow

1. A local client submits a command through IPC.
2. The local session engine validates the command against the calling device's place on the account's statement chain and policy state, and records that device on what the command writes.
3. The session engine invokes provider, git, workspace, or tool services as needed.
4. Resulting state changes become canonical local events and projection updates.
5. Live subscribers receive normalized updates, and recovery metadata is persisted for restart safety.

## Trust Boundaries

- The daemon trusts its own local persistence and execution policy decisions more than any remote client input.
- Provider drivers run at the daemon edge and must not leak provider-native semantics into the core engine.
- Tool and terminal execution cross from normalized orchestration into machine-side effects and therefore require explicit approval and policy enforcement.

## Failure Modes

- A provider driver cannot resume a prior session handle.
- The local event store is unavailable or inconsistent.
- Worktree creation or repo binding fails before a run can start.
- Terminal or tool subprocesses outlive the client connection and require daemon-owned cleanup.
- The daemon loses its relay connection; work on this machine continues, and every device's card reads it `Not reachable · last seen <when>` until the connection is back; a device whose channel is already on a direct path keeps working under that card, and every other device cannot reach it, per [Spec-027 §Fallback Behavior](../specs/027-remote-control.md#fallback-behavior).
- A direct path is lost; the device opens a new connection on the relay channel it still holds, and every stream resumes through the reconnect recovery.

## Related Domain Docs

- [Machine Model](../domain/machine-model.md)
- [Agent And Run Model](../domain/agent-and-run-model.md)
- [Run State Machine](../domain/run-state-machine.md)
- [Repo Workspace Worktree Model](../domain/repo-workspace-worktree-model.md)

## Related Specs

- [Machine Registration](../specs/002-machine-registration.md)
- [Queue Steer Pause Resume](../specs/003-queue-steer-pause-resume.md)
- [Provider Driver Contract And Capabilities](../specs/004-provider-driver-contract-and-capabilities.md)
- [Local IPC And Daemon Control](../specs/006-local-ipc-and-daemon-control.md)
- [Worktree Lifecycle And Execution Modes](../specs/008-worktree-lifecycle-and-execution-modes.md)

## Related ADRs

- [Local Execution Shared Control Plane](../decisions/002-local-execution-shared-control-plane.md)
- [Provider Drivers Use A Normalized Interface](../decisions/005-provider-drivers-use-a-normalized-interface.md)
- [Worktree First Execution Mode](../decisions/006-worktree-first-execution-mode.md)
- [Windows V1 Tier and the PTY in the Daemon](../decisions/018-windows-v1-tier-and-pty-in-the-daemon.md)
