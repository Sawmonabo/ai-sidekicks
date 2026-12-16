# Workflow Model

## Purpose

Define `Workflow` as the reusable, versioned execution template that structures multi-step work inside a session.

## Scope

This document covers `WorkflowDefinition`, `WorkflowVersion`, and `WorkflowRun`, and the relationships among them. Step-level execution semantics are defined in the companion [Workflow Step Model](./workflow-step-model.md).

## Definitions

- `WorkflowDefinition`: a named, durable definition record that holds the node-graph document an author wrote. Every definition is in the one workflow library, and its name is used once there.
- `WorkflowVersion`: an immutable snapshot of a workflow definition's document body at a point in time. Editing a definition creates a new version rather than mutating an existing one.
- `WorkflowRun`: a single execution instance of a specific workflow version within a session. Each run keeps one step record per node attempt.
- The workflow library: every workflow definition on the daemon, visible and runnable from every chat, every project session and the Workflows tab. A definition carries no owning session, project or scope; runs, not definitions, live in sessions, and a run chooses the repository it works in ([Workflow Graph Model §One workflow library (SA-33)](workflow-graph-model.md#one-workflow-library-sa-33)).

## What This Is

The workflow model describes how reusable, multi-step execution templates are defined, versioned, and instantiated. It also describes the relationship between a static definition and its runtime execution instances.

## What This Is Not

- A workflow is not a free-form conversation or ad-hoc sequence of runs. It is an authored document with an explicit node graph.
- A workflow definition is not an artifact. Definitions are first-class persisted records. Artifact publication may represent derivative exports or summaries but must not be the canonical source of workflow definition truth.
- A workflow run is not a single run in the run-state-machine sense. A workflow run executes many steps, and an agent step creates runs — `agent.run` through the run admission, `agent.multiAgent` through `agent.run.create` in the run's own session.
- A workflow is not an external workflow engine (Temporal, Restate). Execution uses the existing daemon-local persistence and run primitives per ADR-002.

## Invariants

- A workflow definition has exactly one active version at a time. Previous versions remain immutable and referenceable.
- A workflow run executes exactly one version. If the definition changes while a run is in progress, the running instance continues on the version it started with.
- There is one workflow library, and a name names one workflow in it: a save, an import or a create whose name another workflow holds is refused ([Workflow Graph Model §One workflow library (SA-33)](workflow-graph-model.md#one-workflow-library-sa-33)).
- Every workflow run belongs to exactly one session, and works in one folder chosen per run: a run started in a session in that session's recorded folder, or, in a chat, in the folder of the project its start names, a run nobody started from a session in the repository its Run now panel or its trigger names or in none, and a sub-workflow child in its parent's.
- A workflow definition has exactly one trigger node. A document with no node, with no trigger, or with a second trigger is refused when it is saved.
- Version immutability is absolute: no mutation of the nodes or edges of a published version. The canvas layout sits outside the version's hashed bytes, so moving a node changes no version.

## Relationships To Adjacent Concepts

- `Session` is the containing boundary for every workflow run. A run started from a chat lives in that chat's session, an unattended run in the one session its workflow owns, and a sub-workflow's child run in its parent's session.
- `Project` is the repository a run works in when the run's session is a project session, or when its Run now panel or trigger names one; no definition belongs to a project ([Spec-015 §State And Data Implications](../specs/015-workflow-authoring-and-execution.md#state-and-data-implications)).
- `WorkflowStep` records one attempt of one node within a workflow run. See [Workflow Step Model](./workflow-step-model.md).
- `Run` (from the run state machine) is the execution primitive an agent step uses: `agent.run` starts its run through the run admission, and `agent.multiAgent` runs a lead and its helpers in the workflow run's session through `agent.run.create`.
- `Agent` (from the [Agent And Run Model](./agent-and-run-model.md)) provides the execution persona for a step's work. A multi-agent step runs its lead and helpers as an orchestration run in the workflow run's own session.
- `Artifact` holds a step payload over 64 KiB, stored with `artifactType: 'workflowOutput'`, the step row keeping its reference; a smaller payload is inline on the step row. Artifacts an agent publishes are outputs of the runs a step created, not of the workflow run itself.
- `Approval` primitives from Plan-009 are used by `human.approval` steps, and every resolution is recorded in `workflow_gate_resolutions`.
- `SessionEvent` transcript captures workflow lifecycle events (`workflow.phase.started`, `workflow.phase.completed`, `workflow.phase.failed`, `workflow.phase.suspended`, `workflow.step.canceled`, `workflow.step.stopped`, `workflow.run.stopped`, `workflow.run.resumed`, `workflow.run.canceled`, `workflow.gate.resolved`). The list is illustrative; the full set of `workflow.*` types is in [Spec-015 §Workflow Transcript Integration](../specs/015-workflow-authoring-and-execution.md#workflow-transcript-integration).

## State Model

### Workflow Run States

| State | Meaning |
| --- | --- |
| `new` | The workflow run has been created but no step has started. |
| `running` | At least one step is executing, or the run is advancing between steps. |
| `waiting` | A step of the run is waiting — on a person (an approval, a form or a chat reply), on a child run held behind its chain's question, or on a spent provider account — and the run is neither progressing nor finished. The wait's cause, and the resume instant where one was armed, are per-step state ([Spec-015 §Park integrity and cancelability (SA-39)](../specs/015-workflow-authoring-and-execution.md#park-integrity-and-cancelability-sa-39)). A step held by the memory gate before it starts reads `waitingMemory` and leaves the run `running`. |
| `succeeded` | Every step reached a terminal state and the run finished successfully. |
| `failed` | A step failed under `onError: stop` after its retries and parked the run, or the run ended on a failure such as `flow.stopError` or a run cap. Only the ended run has a `finishedAt`. |
| `stopped` | A restart interrupted a step and parked the run. The step attempt ended without an error. The run has neither `finishedAt` nor an error. |
| `canceled` | The workflow run was explicitly canceled by a user or system action, through `workflow.run.cancel` ([Spec-015 §Run control (SA-42)](../specs/015-workflow-authoring-and-execution.md#run-control-sa-42)). |
| `crashed` | Recovery could not replay the run or found nothing left to run and no recorded ending. |

Before any step is admitted the run reads `new`. After admission it reads `running` while work runs, waits for memory or is ready and no step has parked the run. Otherwise a waiting step takes precedence over a park, and a failed park takes precedence over a stopped one. Both parks allow `Resume` and `Cancel` and protect the unfinished run from deletion and purge.

Allowed transitions:

- `new -> running` (the first step starts)
- `running -> succeeded` (every step has settled and none failed the run)
- `running -> failed` (a failed step whose `onError` is `stop`, a `flow.stopError` step, or a set run cap elapsing)
- `running -> waiting` (a step waits on a person, on a child run held behind its chain's question, or on a provider usage-limit reset)
- `waiting -> running` (the wait is answered, a person resumes a parked run, or a durable auto-resume schedule fires)
- `waiting -> failed` (a wait times out under `onError: stop` or the last wait clears with a failed step parked)
- `running -> stopped`, `waiting -> stopped` (a restart interrupted a step or could not restore its wait, and no remaining wait or failed park takes precedence)
- `stopped -> failed` (a sibling failure parks the same run)
- `failed -> running`, `stopped -> running` (`Resume` starts a fresh attempt of each parked step and each sibling canceled by the park)
- `running -> canceled` (explicit cancellation)
- `waiting -> canceled` (a parked run is cancelable from `waiting` without precondition)
- `new -> canceled` (canceled before execution begins)
- `failed -> canceled`, `stopped -> canceled` (`Cancel` ends a parked run)
- An unfinished run can end `crashed` if recovery cannot replay it or finds no work and no ending.

### Workflow Definition (no state machine)

Workflow definitions do not have a lifecycle state machine. They exist once created and are versioned through `WorkflowVersion`. A definition carries these flags: whether it is enabled, which arms or disarms every one of its triggers and holds until someone changes it, and whether it is deleted. It also carries its own permission level, set on the workflow and starting at `YOLO`, outside the document's hashed body, so a change mints no version: every run of the workflow uses that level wherever the run lives, a chat's session or the workflow's own, and a change reaches a live run from its next step ([Workflow Graph Model §Node-Kind Taxonomy](workflow-graph-model.md#node-kind-taxonomy)). It carries its tags the same way, outside the hashed body: the person sets them beside the workflow's name in the builder header and an agent through the authoring call, and a change saves at once and mints no version ([Spec-015 §State And Data Implications](../specs/015-workflow-authoring-and-execution.md#state-and-data-implications)). Deleting a workflow is a soft delete: the definition leaves every list and its triggers are never armed again, while its runs stay readable against the versions they are pinned to, and the delete reports how many there are. The values `Keep for later runs` kept for the workflow are deleted with it.

### Workflow Version (no state machine)

Versions are immutable once created. There is no version-level state to manage. The "active version" is determined by the highest version number for a given definition.

## Entity Hierarchy

```
WorkflowDefinition (1)
  └── WorkflowVersion (many, immutable)
        ├── definition_body (the canonical document: name, the trigger node, the nodes and the edges)
        └── WorkflowRun (many)
              └── WorkflowStep (one per node attempt)
```

## Example Flows

- Example: A user authors a workflow whose trigger feeds `analyze -> plan -> implement -> review`. The system creates a `WorkflowDefinition` with one `WorkflowVersion` holding the trigger and four nodes. Starting the workflow creates a `WorkflowRun` bound to that version, and each node leaves a `WorkflowStep` record as it runs.
- Example: A user edits the workflow to add a `test` node between `implement` and `review`. The system creates version 2. An already-running instance on version 1 continues with four nodes. New runs use version 2 with five.
- Example: A workflow is exported to a file. The file is a derivative copy in the one canonical file form. Later execution still binds to the canonical persisted definition version, not to the exported file, and importing the file creates a new definition through the ordinary create path.

## Edge Cases

- A workflow run may be canceled even if some steps have already succeeded. Their outputs remain addressable, and the suspension events in the log keep each wait's cause, while each waiting step reads `canceled` with its live wait members — its `waitCause`, its instants and its spent account — cleared.
- A workflow whose trigger feeds a single node is valid. A node that waits on a person holds the run `waiting` until it is answered; any other node runs and the run ends.
- On restart, the daemon replays the run, restores its waits, keeps settled attempts and continues ready work. A recorded cancellation still takes effect. An interrupted attempt settles `stopped`. `Resume` keeps the run and its completed work. `Retry from this step` starts a separate run from the named node if its latest attempt failed or stopped and the source run is no longer going.
- A full-tier Code step or a shell step whose sandbox cannot start at the Sandboxed level refuses with `workflow.sandboxUnavailable`, and the run takes the step's own `onError` from there; it never runs unprotected.

## Related Specs

- [Workflow Authoring And Execution](../specs/015-workflow-authoring-and-execution.md)
- [Multi-Agent Orchestration](../specs/014-multi-agent-orchestration.md)
- [Session Core](../specs/001-session-core.md)

## Related ADRs

- [Local Execution Shared Control Plane](../decisions/002-local-execution-shared-control-plane.md)
