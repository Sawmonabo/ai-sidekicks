# System Context

## Purpose

Describe the whole-system architecture and its primary external actors.

## Scope

This document defines the greenfield system at the highest level: clients, local execution, remote coordination, external providers, and developer resources.

## Context

The product is an agentic coding runtime for one user and their agents. **Remote control is first-class**: one user, many linked devices, one machine executing. Any linked device does everything the desktop can — read the transcript, send, steer, stop, approve, drive agents, view the diff, use the terminal — while code execution stays on the user-controlled machine that holds the repo.

Primary actors:

- the user
- the user's linked devices
- user-controlled machines
- desktop and CLI clients
- the control plane
- external provider runtimes
- git hosting and repository infrastructure

## Responsibilities

- provide durable sessions the user can reach from any linked device
- keep execution local to the user's machines
- link devices and register machines through the person's own control plane, carry each device's channel straight to the machine wherever the two can reach each other and through that control plane's relay otherwise, and send each notification from the machine, sealed so the control plane cannot read it
- expose one canonical event model for chat, runs, approvals, interventions, and artifacts
- support repo-bound coding flows with worktree isolation and attributable diffs

## Component Boundaries

- `Desktop App` and `CLI` are clients. They render and control; they do not become the system of record.
- `Local Runtime Daemon` is the execution kernel on each of the user's machines.
- `Control Plane` owns the account's statement chain, the device and machine registry, the relay, and the delivery of push notices each machine has already sealed.
- `Provider Drivers` adapt external AI runtimes into the daemon's normalized run contract.
- `Git Engine` and workspace services stay inside the local execution boundary because they touch local code and filesystem state.

## Data Flow

1. The user creates a session from the desktop app or CLI, or opens an existing one from another linked device.
2. The control plane authenticates the device and relays its channel to each of the user's machines, and the channel moves onto a direct path wherever the device and that machine can reach each other; the device opens the session on its [current execution owner](../specs/027-remote-control.md#one-user-many-devices-any-number-of-machines).
3. The local runtime daemon on the session's machine provides the session's workspaces and agents.
4. Runs execute locally through provider drivers and workspace services.
5. Local runtime events append to the canonical local event log and publish live updates.
6. Device linking, machine registration, the direct path's setup, the channel frames that do not go direct and sealed push notices flow through the control plane.
7. Clients read projections from the session's machine, over local IPC on that machine and over the device's channel from anywhere else, to render the session.

## Client Delivery Path

- `CLI` is the first implementation client for the typed local daemon contract.
- `Desktop App` follows as a richer client over the same client SDK and daemon surfaces.
- New local execution capabilities should become consumable through the shared client SDK and CLI path before they rely on renderer-only behavior.

## Trust Boundaries

- The boundary between client and local daemon separates presentation from execution authority.
- The boundary between local daemon and control plane separates code execution from linking, registration and the relay.
- The boundary between daemon and external providers separates normalized run semantics from provider-native behavior.

## Failure Modes

- The local daemon is unavailable, preventing execution on that machine.
- The control plane is unavailable, preventing device linking and any new remote connection to a running session; a channel already on a direct path keeps working.
- Provider drivers fail or drift from expected capability behavior.
- Event projection lag causes stale client views until catch-up completes.

## Related Domain Docs

- [Glossary](../domain/glossary.md)
- [Session Model](../domain/session-model.md)
- [User And Device Model](../domain/user-and-device-model.md)
- [Machine Model](../domain/machine-model.md)
- [Agent And Run Model](../domain/agent-and-run-model.md)

## Related Specs

- [Session Core](../specs/001-session-core.md)
- [Machine Registration](../specs/002-machine-registration.md)
- [Remote Control](../specs/027-remote-control.md)

## Related ADRs

- [Session Is The Primary Domain Object](../decisions/001-session-is-the-primary-domain-object.md)
- [Local Execution Shared Control Plane](../decisions/002-local-execution-shared-control-plane.md)
