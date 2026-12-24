# Changing AI Sidekicks

Read the sections for the change you are making. [Repository instructions](../../../AGENTS.md) apply throughout. When a signature, event, schema or public export changes, inspect all references and definitions. Check the actual callers as well as the desktop import and Cargo dependency graphs. Include older paths that could now use the same exported capability.

## Project map

AI Sidekicks is an agentic coding desktop runtime: one user and their AI sidekicks (Claude Code, Codex) building software in live sessions. The session is the primary object ([ADR-001](../../decisions/001-session-is-the-primary-domain-object.md)). Three layers: a local runtime daemon (provider processes, git worktrees, terminals, SQLite), a control plane (auth, device directory, encrypted relay, the account's data in SQLite), and clients (the `sidekicks` CLI first, then the Electron desktop). The daemon, the CLI, the contracts' source and the control plane are Rust, under `crates/`; the desktop is TypeScript with Electron and React. The wire's types are serde shapes with garde checks; the desktop reads its service's messages as the TypeScript types generated from them, and the Ajv checks generated beside them hold only what reaches the desktop from elsewhere, such as a file or an address; the control plane is `axum` on Cloudflare's `worker`; Cedar (`cedar-policy`) for approval policy; the PTY runs inside the daemon on every operating system. Apache-2.0.

**Agent in code and docs, sidekick on screen.** The concept is an agent: `AgentDefinition` is a saved one, `Agent` a live one in a session, and identifiers, file names and explanatory prose say agent. "Sidekick" is the brand and the word a person reads: on-screen strings, the `Sidekicks` destination and its `#/sidekicks` addresses, the `sidekicks` CLI, `@ai-sidekicks/*` packages, and the names a provider sees (`sidekicks:codex-<name>`).

**A provider is an open id behind the driver interface.** Claude Code and Codex are today's providers, not the final set: each driver describes itself and the screens read what it offers, so no code outside a driver branches on which provider it is, and a provider added touches only its driver.

Features: [README.md](../../../README.md). What is left to build and in what order: [`docs/architecture/cross-plan-dependencies.md`](../../architecture/cross-plan-dependencies.md). What has shipped: `git log --oneline --grep 'Plan-'`.

### Locations

A Cargo workspace and a pnpm workspace, both built with Turbo.

- `apps/desktop/` — the Electron app (main, preload, React renderer).
- `crates/` — every Rust crate, each folder named as its crate, and a crate's TypeScript in its `js/` folder under its `@ai-sidekicks/*` name; [`crates/AGENTS.md`](../../../crates/AGENTS.md#layout-and-names) says what each holds.
- `tools/` — repository scripts: the test runner wrapper, mutation shards and pre-commit worktree lock, tested in `tools/__tests__/`, plus the coverage table and the WebAssembly packages' `dist/` layout.
- `docs/` — see [Docs](#docs), plus `vision.md` and `reference/` (provider wire references, and `commands.md`, every command and program name).
- `.claude/`, `.codex/` — tool config. `.github/workflows/` — CI, docs checks, secret scan. `patches/` — pnpm patches.
- `.worktrees/`, `.agents/tmp/` — gitignored worktrees and private state, including temporary research.

## Contracts

**Fix in place. No backwards compatibility, no migrations, no deprecation shims.** When a type, schema, table or API changes, change it and every caller in the same PR. A `v2` beside a `v1`, a compat adapter or a data migration is a defect. Kept code is brought forward: its owner, names, comments, types, tests and docs say what it is now; nothing is left in an old shape for a later build to sort out.

**One source of truth per fact.** A constant, a schema, a config value lives in one place and is imported; a second copy is a defect. A value moves to `crates/sidekicks-contracts` (its TypeScript generated into `crates/sidekicks-contracts/js`) only when a second independently developed surface asserts it, or it is a wire enum or schema; two consumers alone never justify it. A contract is imported from the public module that exports it, by its path under the package's topic folders, `@ai-sidekicks/contracts/<topic>/<module>`; the package has no root entry and no barrel, and `event/version`, `git/shared`, `internal/*` and `checks/*` are private to it.

**Validate at real boundaries.** Validation and error handling sit where data crosses in from outside: a provider, a file, the network, another process, a person's input. Inside, typed values are trusted and not re-checked layer by layer. The desktop reads its own service's messages as the generated types and checks none of them, since both sides come from one source; the service checks what it receives.

## Dependencies

**Prefer a maintained library over new code.** If a well-maintained dependency already solves the problem, use it. Home-grown parsers, schedulers, validators and utilities are code the project maintains forever. The same holds for provider features: when Claude Code or Codex already does it — a wire verb, a hook, a flag — use that and build only the smallest bridge. A provider's own decision is never restated in our code: no copy of its validation rules, its settings merge, its checks or its precedence. Ask the provider for its answer (a command, a request, a field it reports) and show that answer in the provider's words. Our code never refuses, hides or fails something the provider itself accepts, and adds no way to fail that using the provider directly does not have; a claim that the provider's own answer falls short is checked at the provider's source and against what the peers do before any copy of ours is kept.

**Record a real dependency choice.** When a library is added, swapped or deliberately not used, say in a sentence or two what was considered and what decided it (maintenance, correctness, API fit, licensing, weight, security, runtime cost), in the owning spec or plan, an ADR for a one-way door, or the PR description. Take the newest release; if it breaks something that worked, step back one release at a time and record what broke. A version a doc pinned is no reason to stay behind.

## Removal

**Remove unused paths.** No dead code, unused exports, commented-out blocks, placeholder branches, forwarding-only wrappers, or defensive checks for cases that cannot happen. A contract is not a callable API: `crates/sidekicks-contracts` may hold a method's types and refusal codes before the daemon serves it, and a client may list a method a planned feature will call; a stub, refusing client, status word or placeholder data never stands in for an unbuilt handler. Find dead code with the tools — `knip` for exports and files, `tsc` for locals, and in `crates/` rustc's `dead_code` lints and `cargo shear` for dependencies and unlinked files, the call graph for unreachable functions — and check each hit against the documented-consumer exceptions below before removing it. A change is done when the diff holds only what the feature needs.

**Delete over deprecate.** Removing a feature removes its code, tests, docs and config in one PR; half-removed features are where slop accumulates. A test that fails on behavior that was deliberately removed is deleted, never repaired, and the behavior is never restored to make a test pass.

**Unfinished is not dead.** Several features are partly built, Remote Control (driving a session from another device or a phone) among them. Before deleting code that looks unused, `rg` its name across `docs/specs`, `docs/plans`, `docs/decisions` and `docs/architecture/cross-plan-dependencies.md`; what a document claims stays untouched, with no comment or marker. The unused-code report (`knip.json`) has five exemptions, in the owning workspace, each but the last two leaving in the change that builds or imports its consumer:

- a file kept for an unbuilt consumer: one `ignoreFiles` entry, its exact path (never a directory or glob), with a plain-word comment naming the consumer; it clears only that file, so a chain of unwired files takes one entry each;
- an export a document claims: a `@consumedBy <plain words>` tag naming no document or task, on each specifier the report flags (a barrelled export flagged at barrel and declaration carries two);
- a library the design names, installed before any code imports it: one `ignoreDependencies` entry naming in plain words the feature that will import it;
- an operating-system program code or a test runs, or a runtime's built-in module code or a test imports, which no package installs (`scutil`, `xdpyinfo`, `cloudflare:workers`): one `ignoreBinaries` entry for a program or one `ignoreDependencies` entry for a module, with a comment naming what runs or imports it and why the system or runtime supplies it;
- the contracts generator's folder, `crates/sidekicks-contracts/js/src/generated/`, whose files export every wire type the Rust contracts declare whether or not any TypeScript imports it: one `ignoreIssues` glob, `src/generated/**`, in the `crates/sidekicks-contracts/js` workspace, clearing only `exports` and `types`; no hand-written file sits in that folder.

A screen's tests for an unbuilt wire are deleted in the change that builds the wire. Nothing is wired to quiet the report, and nothing the design requires is deleted to quiet it.

## Resources

**Resource budgets are acceptance criteria.** Memory, processor, disk and network traffic, process count and responsiveness count as much as behavior. Prefer bounded, event-driven work over polling, duplicate state and unbounded queues or caches. For a change that affects them, name the workload and budget first and measure once after the change, against its budget; never claim low overhead or better performance without the numbers. A resource bug (a leak, an unbounded queue, needless polling, a slowdown the change causes) is fixed in the change, and so is a figure far off its budget. Other tuning waits for the endurance reference run (the console-polish unit): until the endurance tier gates every PR, a change takes no repeated or alternating rounds, benchmark campaigns or endurance runs, and a near miss is named in the PR description or integration report with its figure and budget. No budget is met by changing what a person sees: not the look, richness, wrapping, styling, wording or results; a budget that cannot be met without one is reported to the person as a gap.

## Docs

- `docs/specs/` what a feature is · `docs/plans/` how it gets built · `docs/decisions/` ADRs (Type 1 reversible, Type 2 one-way) · `docs/domain/`, `docs/architecture/`, `docs/operations/` reference.
- Each folder's template file holds an optional skeleton. A new spec or plan starts `draft` and becomes `ready`; existing ones keep their status. A document records what was intended when written: later code changes do not reopen it, change its status or need an audit. Edit one only to make it say something different. No spec, plan or ADR is authoritative: a status (`approved`, `ready`) and an ADR's type describe the document, and neither holds back a change the user asks for or a better design, library or architecture.
- Link to a heading as an ordinary markdown link (`[Spec-005 §Heading](../specs/005-x.md#heading)`); `lychee` checks links in CI. A doc names code by path and symbol, never by line number or a count a code change breaks (lines, files, call sites, tests). Renaming or moving a heading or file fixes every link and path to it in the same commit (checklist: `docs/operations/failure-mode-catalog.md`).
- A document says what the product will be and carries no history. The current design outranks any older prose: an older phase or tier scheme, dated audit box, amendment log, "previously" sentence or review note is rewritten to the current design or deleted, never kept beside it. History lives in git and `docs/archive/`. No doc claims to be locked, frozen or final, or to outrank a later change.
- Specs, plans and ADRs are each numbered from 001 with no gaps; removing one renumbers every later one in its folder in the same change (file name, title, header number, ids built on it like `CP-010-4`, headings, anchors, references). A spec and its plan do not share a number; each names the other in its header. Numbered series inside a document (phases, tasks, obligations, invariants, decisions, steps) run without gaps and renumber the same way.
- `docs/archive/` is history, never updated or used for current work; anything worth keeping for the record can move there.
- `docs/backlog.md` lists only work blocked on the outside world.
