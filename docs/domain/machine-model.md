# Machine Model

## Purpose

Define the machine-local execution authority a session runs on — the one machine that executes while the user drives it from any linked device.

## Scope

This document covers the machine's ownership, registration, reachability, and its relationship to runs and workspaces.

## Definitions

- Machine: a computer whose background service (the local daemon) runs sessions. On screen it is the machine's name, and `This computer` on the machine itself.
- Reachability: whether the person's other devices can reach the machine now. It is `Reachable` while the machine's relay connection is up, and `Not reachable` once 45 seconds pass without a frame on it.

## What This Is

A machine is the computer where a session's work actually happens. It owns provider processes, tool execution, repo access, and local persistence. It carries no trust level of its own: trust is given per project, never per machine.

It is the "one machine executing" half of the product model. A person can have several machines. Only the current execution owner can run a given session. The user's devices read a session and send it work, but they execute nothing themselves. The desktop app on a computer that runs the service acts with that machine's own key, so the computer is one machine under one name, never a machine and a device ([User And Device Model](./user-and-device-model.md)).

## What This Is Not

- A machine is not a user.
- A machine is not a device. A device executes nothing.
- A machine is not a session.
- A machine is not a provider driver.
- A machine is not a single run.

## Invariants

- Every machine belongs to exactly one user — the account holder whose devices drive it. There is no second owner, and no other account can register it or reach it.
- Execution remains local to the machine; the control plane does not become the code-execution authority.
- Machine reachability and run state are separate concerns.
- A machine may host multiple agents and runs; what it admits is decided by the memory gate, which starts work while the machine has the memory for it.
- A machine is registered with the control plane under its own id and its owning user, never under a session. The service mints that id and the machine's Ed25519 identity key at its first start, with its X25519 channel key; each key is kept as its own item in the machine's credential store and never leaves the machine, and both are minted again only when a removed machine is linked again, or at a sign-in that finds them lost or changed, with the replacement trusted only once the person's passkey signs it on the sign-in page.

## Relationships To Adjacent Concepts

- `User` owns the machine.
- A `Session` starts on the machine in view. [Move or copy](../specs/027-remote-control.md#moving-or-copying-a-session) can hand execution to another linked machine or create a separate session there.
- `Agent` instances are bound to a machine for execution.
- `Run` instances execute on a machine.
- `RepoMount`, `Workspace`, and `Worktree` are local resources made usable by a machine.

## State Model

| State | Meaning |
| --- | --- |
| `reachable` | The machine's connection to the relay is up. Its card reads `Reachable`. |
| `not reachable` | 45 seconds have passed without a frame on the machine's relay connection. Its card reads `Not reachable · last seen <when>`. |

Reachability is read from the machine's relay connection and from nothing else, and nothing about it is written to a session's log. The machine card also shows the service version, and another device needs a common protocol to drive the machine. Each side offers its current protocol and the previous one when available. Without a match the remote view is read-only.

## Example Flows

- Example: The user installs the app on their workstation. At its first start the service mints the machine's id and identity key and reads the computer's own friendly name; once it is signed in to the hosted account, through the sign-in its background service runs, it registers under that id and the user's account, and the user's other devices see it as `Reachable`. Opening a workstation session from a phone leaves it running on the workstation.
- Example: A machine loses provider connectivity but still has local repo access. The machine stays `Reachable`; the failure is reported for that provider and the runs that use it, not as a state of the machine.

## Edge Cases

- A session stays valid while its machine is not reachable; the user's devices show the machine as `Not reachable · last seen <when>`, and nothing queues on their behalf.
- A machine can be reachable even when it is currently hosting no agents.
- Removing a machine on the Devices page stops the user's devices reaching it; its sessions stay on it, and it comes back only as a new computer joins, at its sign-in with one of the account's passkeys or by linking. Linked again, it first mints a new identity key and a new channel key under its same machine id, and its new `machine.added` moves every device's pin for that id; its store, sessions and id stay. Removing a machine does not touch the account.

## Related Domain Docs

- [User And Device Model](./user-and-device-model.md) — the user who owns the machine, and the devices that drive it without executing anything themselves.
- [Trust And Identity](./trust-and-identity.md) — a machine joins the account through the account's statement chain: the first machine opens the chain with a `machine.added` statement it signs itself, and every later machine joins either at its sign-in, its `machine.added` signed by one of the account's passkeys, or by linking, which records its `machine.added` signed by the device or machine that links it. That is the whole of a machine's identity. What its agents may do is decided by the session's permission level, the approval rules the providers keep, and the trust given per project and per tool server, never by the machine.

## Related Specs

- [Machine Registration](../specs/002-machine-registration.md)
- [Local IPC And Daemon Control](../specs/006-local-ipc-and-daemon-control.md)
- [Remote Control](../specs/027-remote-control.md)

## Related ADRs

- [Local Execution Shared Control Plane](../decisions/002-local-execution-shared-control-plane.md)
- [Default Transports And Relay Boundaries](../decisions/008-default-transports-and-relay-boundaries.md)
