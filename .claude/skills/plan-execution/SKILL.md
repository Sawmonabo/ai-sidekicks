---
name: plan-execution
description: Build one phase of a docs/plans/NNN plan as one PR — analyst, implementer, one reviewer, Codex check; naming a plan is not a trigger.
---

# plan-execution

Use this when you want a plan phase built as a pull request with a fixed shape. It is one way to work, not the required one. Normal development does not need it: a request that merely names a plan is ordinary work per [CONTRIBUTING.md](../../../CONTRIBUTING.md).

## What a phase PR is

One branch off `develop`, one PR, the phase's tasks as commits, `Plan-NNN Phase N` in the PR title so [`preflight.mjs`](scripts/preflight.mjs) can find it later.

The title token is the only durable record that the phase shipped. A squash merge inherits the PR title as the commit subject, and the subject is what the preflight check reads. Put the token in the title before you open the PR, not after.

## Before dispatch

Run:

```bash
node .claude/skills/plan-execution/scripts/preflight.mjs docs/plans/NNN-*.md <phase>
```

It checks four things (see [`references/preflight.md`](references/preflight.md)). Fix what it names, or decide it does not apply and go on — it is a check that answers four questions the plan file cannot, not a gate.

## Roles ([`references/roles.md`](references/roles.md))

- **plan-analyst** turns the phase section into a task list: task, files, done-when. No YAML, no ids.
- **implementer** writes one assigned change and proposes a commit message. Subagents do not run git; the orchestrator commits.
- **code-reviewer** independently reviews the assigned change and reports every finding with a severity. The orchestrator assigns corrections, including nits, to the original implementer and returns them to that reviewer for focused rechecks when possible.

Dispatch one implementer per task. Follow the [assignment rules](../../../docs/operations/development/review.md#assignment). Order work by ownership, interface and file dependencies. Pass the current phase and user constraints to every role.

## Loop

Write and review each change, reconcile shared paths, fix all findings and commit with hooks. Review the integrated result even after clean merges.

Once the reviewed source is integrated, follow [combined validation](../../../docs/operations/development/review.md#validation). Use the following aggregate only if every included case and subprocess is authorized. Otherwise select the permitted checks separately.

```bash
pnpm typecheck && pnpm lint && pnpm test
```

Repair failures, verify the affected cases and arrange one fresh review of the integrated PR. Push and open the PR within the user’s authorization.

Commit messages follow the repo convention: `type(scope): subject`, one commit per task, no governance identifiers in product code.

## Codex check ([`references/codex-gate.md`](references/codex-gate.md))

```bash
node .claude/skills/plan-execution/scripts/codex-gate.mjs <pr> --advisory
```

On a `develop` PR this reports the Codex verdict and open threads. Read them; fix every finding; two rounds, then decide. On a `main` PR run it without `--advisory` and merge only on `merge_ok=1`.

## Done when

Read the review and resolve its findings. Require CI for PRs targeting `main` only. Once the user merges the PR or authorizes you to merge it, verify the merge and delete the finished branch.
