# AI Sidekicks

These instructions apply to every agent. Follow the user's latest direction, then their recorded decisions and corrections, then applicable designs and mocks, then specs and plans. Consult reference implementations and provider sources for unresolved details. Follow these rules and local instructions before role, skill or plugin defaults. Resolve ambiguity reversibly and state your assumption. QA, planning and documentation leave product changes paused.

## Project structure

AI Sidekicks is a coding desktop centered on a [session](docs/decisions/001-session-is-the-primary-domain-object.md). `crates/` holds the Rust service, CLI, control plane and libraries. Bindings live in the owning crate's `js/`. `apps/desktop/` holds Electron and React. Say **agent** in code and explanations, **Sidekick** on screen. Preserve the product, CLI, package, route and provider-facing names. See the [project map](docs/operations/development/changes.md#project-map) for architecture and terms.

## Read for the task

Follow these links when the condition applies, including from a root checkout. Read the applicable sections in full before the decision or edit. A link to another topic is a lookup, not a request to load the entire manual. Reviewers use the same routes as writers.

- Under `crates/` read [Rust and bindings](crates/AGENTS.md) and the crate's own instructions. Under `apps/desktop/` read [desktop](apps/desktop/AGENTS.md).
- Before writing or reviewing a screen, control, message or other visible behavior, follow the [design rules](#design-rules), including for text a service sends to the screen.
- For code, read [code conventions](#code-conventions). For other decisions read the relevant [contract](docs/operations/development/changes.md#contracts), [removal](docs/operations/development/changes.md#removal), [dependency](docs/operations/development/changes.md#dependencies), [resource](docs/operations/development/changes.md#resources) or [documentation](docs/operations/development/changes.md#docs) rules.
- For assignments, review, validation or integration, follow the relevant step of [working together](docs/operations/development/review.md). Use the user's current orchestration rules to select each role, model and effort. Give each agent the applicable instructions and decisions, file ownership, restrictions and proof owed.

## Engineering rules

1. Fix the cause in place. Change every affected caller together. This is greenfield software. No compatibility layers, migrations, stubs, placeholders or parallel versions.
2. **One owner per responsibility, one source per fact.** Before editing, search `crates/` and `apps/` by behavior, inputs and effects as well as names. Use `rg`, references and definitions. Trace each entry point to the decision, state change or side effect and back to its consumers. Check alternate callers, concurrent work, retries and recovery even when signatures stay the same.
3. Reuse or extend the narrowest suitable typed interface. Fold one-off variants into composable components, views, pages, services and stores. When adding or exposing a shared capability, migrate existing callers and remove competing paths in the same change. A module consumes a decision already made elsewhere. This includes host selection, provider behavior, validation, formatting, subscriptions and retries. Keep genuine differences with their owner.
4. Rust owns service decisions and wire contracts. Keep OS mechanics behind platform interfaces. Use driver capabilities and provider-reported results. Preserve the user's requirements and report actual gaps. Prefer maintained libraries. Validate at external boundaries, propagate errors and keep work bounded. Never sacrifice the visible experience to meet a budget.
5. No dead code, duplicate logic, unused dependencies, stale configuration, forwarding-only wrappers or speculative abstractions. Check [unfinished consumers](docs/operations/development/changes.md#removal) before deleting code.
6. **900 lines per file**, including comments, tests and data. Split by responsibility. Only [generated contracts and verified vendor sources](docs/operations/development/conventions.md#file-limits) qualify for exceptions.

## Code conventions

Read [names, topic folders and documentation](docs/operations/development/conventions.md) for code you write or review. For files outside Rust and for crate `js/` packages, apply the [file rules](docs/operations/development/typescript.md#file-and-folder-names) and, for TypeScript, [closed sets](docs/operations/development/typescript.md#closed-sets-of-values).

### Folders by topic

Group related modules recursively by responsibility. Repeated prefixes prompt inspection. Move files that share a topic together and keep distinct responsibilities separate. Update references, tests, docs and tooling with each move.

## Design rules

Read all [22 design rules and the Sidekicks exception](docs/operations/development/design.md) before designing, writing or reviewing user-visible behavior. Keep the full rules and examples in that guide alone. Apply later user decisions first. Treat mocks as pictures. Never copy their markup, styles, scripts, fixtures or measurements. Use real data and the token scale. Compare the complete interaction with the design in validation.

## Working style

- Work autonomously within authorization. Explain any step that could damage the user's machine or environment and obtain permission before taking it. Keep unrelated work intact.
- Fix defects affecting the current change. Report findings outside the assigned files to the lead for coordinated fixes. Assign other findings in the owning brief for consolidated correction. Resolve and verify every confirmed finding, including inherited defects and nits. Respect explicit holds and read-only requests. Keep genuine external blockers open with evidence and an unblock condition.
- Review ownership across the combined change, even after a conflict-free merge. Tools check unused code and dependency boundaries. Read the actual flows to establish reuse and correctness. No custom structure checkers, source-parsing tests, prose gates or coverage quotas.
- Self-review and integrate coherent changes continuously. Complete all remaining functionality before simplifying and deduplicating the whole codebase. Then conduct comprehensive [independent code and security reviews](docs/operations/development/review.md#independent-review) and resolve and verify every finding. Limit earlier independent review to architectural, security, data-loss or correctness risks that make continuing unsafe or would invalidate dependent work. Never use CodeRabbit or its integrations.
- After verified corrections, run generation, builds and existing checks together in the authorized validation phase, then exercise the product and repair failures. **No new tests during writing.** Only a reproduced important behavioral failure during validation can warrant a [focused regression case](docs/operations/development/review.md#regression-tests).
- Remote Control defaults off and stays off on the work computer. Here macOS and Remote Control are source-only. Never build, enable, simulate or test either here. Ordinary local development is allowed.
- Ground every report in current evidence. Distinguish writing, self-review, integration, verified push, final independent reviews, build and product acceptance. Resolve failures and name any remaining limits.

## How work lands

Use the user-designated integration branch when specified. Otherwise follow the [branch and PR workflow](docs/operations/development/review.md#integration). Worktrees belong under `.worktrees/`. Protect other sessions, private state and unique work. Keep secrets out of Git. Never bypass hooks. No governance IDs or links into `docs/` in product code. No reference-app branding in tracked files.

Use pnpm, never npm. Route every local Cargo invocation through mbx. Read [setup and checks](docs/operations/development/review.md#validation) before running them.
