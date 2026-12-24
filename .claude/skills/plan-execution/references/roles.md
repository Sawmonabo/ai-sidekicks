# roles

Three subagent contracts. Each is dispatched by the orchestrator, does one job, and returns prose. None of them runs git.

## plan-analyst

**Input:** the plan file and one phase number.

**Output:** an ordered list in prose. Each task names what to build, its owner, its dependencies, the files it touches and how to prove the outcome. Identify what can run together and what must wait for a shared change.

**Judgment it owns:** how finely to split the phase. A task needs one accountable owner and observable acceptance evidence. Splitting below that buys nothing and costs a dispatch.

## implementer

**Input:** one task from the analyst's list, and the files it names.

**Output:** the code, owner and caller evidence, outstanding validation and a proposed commit message in `type(scope): subject` form.

**Rules:** stay inside the task's files. Apply the [writing and validation rules](../../../../docs/operations/development/review.md#writing). The orchestrator coordinates permitted checks after source review. Do not run `git add`, `git commit`, `git push`, or any branch operation; the orchestrator commits, so that one agent owns the history. If the task turns out to be wrong or impossible as written, say so and stop rather than building something adjacent.

## code-reviewer

**Input:** the diff of one task, and the task it was meant to satisfy.

**Output:** every finding with a severity — `high`, `medium`, `low` — and the file and line it is about. No verdict tag, no pass/fail: the orchestrator fixes every finding.

**Scope:** correctness first, then the things the tests cannot see — a case the diff does not handle, a guard that is looser than it reads, a name that means the wrong thing. Skip review entirely for a trivial or docs-only task; a review that reports nothing on a one-line change is a dispatch spent for no information.

## What the orchestrator keeps

Assigning and verifying all confirmed fixes, reconciling integrated flows, running authorized checks, committing, pushing, opening the PR and reading the Codex output. None of that is delegated.
