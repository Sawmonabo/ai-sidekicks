# Working together

Use the section for the current step. The [root instructions](../../../AGENTS.md) apply in every phase. Every team member follows the user's scope and the same rules for evidence and ownership.

## Assignment

- Reconcile the current request, later decisions, relevant designs, existing source and expected outcomes. Give one person responsibility for the complete interaction across layers.
- Split by dependencies and behavior first. Reserve exact files second. Search active assignments as well as the tree. Two agents editing different files can still implement the same decision. Agree on one writer for each shared change, its inputs, outputs, errors and consumers. Release dependent edits when that interface is settled. Integrate the change with all callers.
- Give each agent the original request, controlling decisions and sources, role, phase, owner, relevant files and symbols, checkout and base revision, edit boundaries, expected behavior, permitted commands and proof owed. Include newer decisions that override older instructions. Point to the specific sections to read. Keep unrelated history out of the brief.
- The lead selects the latest available model in the designated family and the effort specified for the role in the current orchestration instructions. Use explorers for factual lookups. Implementers return specific unresolved technical or architectural questions to the lead with evidence, then continue at their assigned effort once the decision is clear.
- Parallel reads are safe. Keep independent work moving while the lead resolves overlap. The lead controls assignments, the Git index, shared build outputs and integration unless the user explicitly delegates them. Use one checkout where possible.

## Writing

1. Trace the entry points to the owner of each result and back from each effect to its callers. Check other names and languages, old paths, startup, retries, background work and recovery. Reuse the existing implementation or extend it with its consumers. Decide which differences are real before combining behavior. Keep separate policies or lifetimes where required.
2. When introducing a common capability, search for older direct paths even outside the diff. Replace them in the same change. Report reserved files to the lead for coordinated edits. Read [removal](changes.md#removal) before deleting an apparently unused path.
3. [Format owned changes](../../../CONTRIBUTING.md#hooks) before self-review. Isolate the intended version of a shared file, leaving unrelated edits intact. Review the proposed result by reading the changed files, callers and effective configuration. Use `git diff --check` and required commit hooks. Fix defects affecting the change. Record every other finding with evidence and an owner in the relevant brief for consolidated correction and final review. During write-first work leave installs for builds, generation, compilation, suite runs, live probes and launches to the combined validation phase. Keep evidence of what remains unverified.
4. Keep useful existing checks compatible with changed contracts. Merge equivalent cases while keeping distinct assertions. Remove obsolete cases with their behavior. No new tests, test-only fixtures or harnesses during writing, including for hypothetical expensive failures.

## Independent review

During implementation, self-review each complete interaction and integrate it with its callers. Skip routine independent reviews per feature, assignment or commit. Seek immediate independent review only for an architectural, security, data-loss or correctness risk that makes continuing unsafe or would invalidate dependent work. Hold only the affected work, record the risk and verify its resolution before proceeding. Limit the review to that risk. Keep other work moving.

After all remaining functionality lands, **simplify and deduplicate the whole codebase**. Include existing and untouched areas. Trace shared behavior across layers, consolidate competing implementations at their owner, migrate callers and remove obsolete paths while preserving real differences.

Then use fresh reviewers for **comprehensive independent code and security reviews** of the resulting tree. Include earlier risk decisions, conflict resolutions and substantive rewrites. Early reviews never replace these reviews. Read the requirements and current design, the integrated implementation and its callers and callees. Check each interaction, including absence, denial, cancellation, retry, restart and durable result. Inspect security and resource boundaries. Apply [code conventions](conventions.md) and relevant area instructions to every reviewed file.

For each shared behavior, record a short trace in the existing report.

- Which callers reach which owner, through which interface, and what result reaches them?
- Which old paths disappeared? What justifies any remaining differences?
- Can another caller choose the platform, reapply policy, subscribe, write, retry or deliver the same action independently? Check concurrent changes and consumers beyond the diff.

Report every finding with severity and evidence. Fix every confirmed finding, including inherited defects and nits. Severity orders the work. It never authorizes leaving a defect behind. A read-only reviewer or writer with restricted paths sends the finding to the lead. After both reviews, the lead groups corrections by owner and root cause, including all earlier findings. Keep the original implementer for corrections and the same independent reviewer for focused verification where possible. Verify every fix and affected path at the corrected revision. Confirm complete requirement coverage before validation. A held action stays open and separate from completed work. For an external blocker give the attempts, observed result and unblock condition in the PR or report and use `docs/backlog.md` if it outlives the PR.

## Integration

For a user-directed integration branch, commit coherent self-reviewed changes there as they become ready. Keep unrelated edits out. Compare the exact staged content with the self-reviewed selection. Pause concurrent writes briefly during the required check-only hooks. Verify the committed tree against that selection and confirm that pending edits survived. On failure, correct the intended files and review the delta before staging again. Push to the matching branch as authorized and check the remote tip. Release satisfied source dependencies and checkpoints after self-review, integration and verified push. Preserve unmet prerequisites and unsafe holds. If a prerequisite changes, invalidate affected evidence through dependent callers and recheck those paths before restoring readiness. Record source completion, final independent reviews and runtime acceptance separately.

For an ordinary [pull request](../../../CONTRIBUTING.md#pull-requests), branch off `develop` as `<type>/<topic>`, open a PR and squash-merge. Each PR gets a fresh reviewer subagent. GitHub CI runs on pushes to `main` and pull requests targeting `main`. Scheduled and manual checks also run only on `main`. Follow the [commit conventions](../../../CONTRIBUTING.md#commits) in both workflows.

Compare the base, both inputs and the combined result after merges, rebases, cherry-picks, conflict resolutions and hook rewrites. Even a clean merge needs a fresh comparison of the actual flows across assignments. Look for restored dead code, stale exports, duplicate rules or tests, broken registrations, oversized files and misplaced modules. Repeat after repairs. Record evidence in the owning report before closing the affected claim.

## Validation

After all findings are resolved and verified, the lead coordinates generation, the combined build and existing checks, then real product acceptance and repairs. Scope commands to the change and permitted environments. Documentation work needs review, formatting and link checks. Product work uses the applicable existing checks and real interactions. A source-only scope prohibits running its fixtures, simulations, subprocesses or tests even indirectly. Inspect aggregate commands first and select allowed cases separately. On the work computer leave macOS and Remote Control for later validation on the personal Mac, with Remote Control isolated. Heavy, endurance and mutation runs require separate authorization.

pnpm 10.33.2, Node ≥ 24.21, and the Rust toolchain `rust-toolchain.toml` pins, which rustup installs. Never `npm` (the workspace uses pnpm's `catalog:` protocol, which npm cannot read).

- Run `pnpm install` in each new worktree before building Rust. It installs the Git hooks and builds the JavaScript and grammars the daemon embeds. After editing those inputs, run `pnpm --filter @ai-sidekicks/daemon-engines build` before building the daemon directly.
- `pnpm typecheck` · `pnpm lint` · `pnpm test` · `pnpm build` · `pnpm format` — Turbo runs the builds, lints and tests for both workspaces. `pnpm format` runs Prettier and `cargo fmt --all`.
- On a development machine every `cargo` command runs through `mbx`, the shared compile cache and scheduler, whose policy is the tracked `.mbx.toml`; CI builds through plain Cargo. The setup is [the Rust build cache runbook](../rust-build-cache-runbook.md)

Use the relevant [Rust checks](rust/checks.md) and [desktop checks](desktop/checks.md). For the integrated tree use `pnpm structure:dead-code` (knip) across workspaces, `structure:layering` (dependency-cruiser) in the desktop, and Cargo's dependency graph, `cargo shear` and Rust unused-code diagnostics for crates. Inspect each hit and search references to reachable but unused exports. These tools identify structural problems. Establish ownership, equivalent behavior and actual caller migration by reading the flows.

Exercise complete user actions including failures and recovery. Compare rendered UI, interaction, focus and accessibility against the approved design. Record revision, environment, workload, command or action, expected and actual outcome. Fix root causes, independently review the changes and repeat failed and affected checks. Avoid rerunning unrelated suites. Confirm the final verified revision is the one delivered.

## Regression tests

Add a permanent case **only during validation** for an important behavioral failure actually reproduced there, such as lost work, a permission violation, broken recovery or double delivery. First use existing checks or a disposable trial. If existing coverage misses the defect, prefer extending the closest case. Keep the smallest proof that exercises the real behavior, including the actual guard if named. Record impact, trigger and failing and passing results with their revisions. A case that passes with the feature removed proves nothing.

Fix ordinary compiler, formatting and lint failures directly. No new cases for risk alone, coverage, wiring, source shape, generated code, derives or getters. A historical scenario or test brief specifies what to prove. It does not require a new test.

## Repository safeguards

1. **No secrets in the tree.** The pre-commit hook scans staged files on every branch when Gitleaks is installed. GitHub scans pushes and pull requests to `main`.
2. **Never `git commit --no-verify`.** The hook is the secret scan.
3. **Product code (`crates/`, `apps/`) carries no governance identifiers** — no `Spec-NNN`, `Plan-NNN`, `ADR-NNN`, `BL-NNN`, invariant or task ids, links into `docs/`, PR numbers, review history — and no reference-app branding. No tracked file, code or doc, names a reference app. Applied by reading; there is no lint rule and none is to be added.
4. **Git worktrees live under `.worktrees/<name>/`.** Removing one another session is using breaks that session (2026-07-07 incident), so harness removals refuse while it is occupied. `python3 .claude/hooks/worktree-occupancy.py --occupancy <path>` prints the occupants; empty means free. Never bypass occupancy protection during cleanup.
5. **No home-made structure checkers.** No source-parsing test suites, census tests or prose-claim gates; a structural rule is a line in a standard tool's config (ESLint, knip, dependency-cruiser, Clippy, `cargo shear`) or a sentence in an `AGENTS.md`. Nothing enforces what a document says, how it is worded, or which words appear — no test, no script. 41,000 lines of such tests were deleted on 2026-09-09. The contracts' one compile-time assertion that each wire name they declare follows the wire grammar (`is_wire_name`, with `is_protocol_method_name` for the protocol's `$/` names, in `crates/sidekicks-contracts`) is no structure checker: it reads only the names the contracts declare, where they declare them, and parses no source.

Research scratch belongs under `.agents/tmp/<topic>/`. Keep private records out of Git and tracked links. Move lasting findings into their owning document with sources. After integration and remote verification, check occupancy, untracked files, uncommitted edits and unique commits before retiring this run's worktrees and temporary branches. Preserve private state, recovery refs, other sessions, unresolved stashes, shared caches, SDKs and active builds. Remove owned scratch and redundant outputs, use [scoped mbx cleanup](../rust-build-cache-runbook.md#reclaiming-disk) and verify remaining checkouts and disk usage.
