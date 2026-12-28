# ADR-022: V1 CI/CD, Pre-Commit Hooks, and Release Automation

| Field | Value |
| --- | --- |
| **Status** | `accepted` |
| **Type** | `Type 1 (two-way door)` — see [Reversibility](#reversibility-assessment) for axis-by-axis time-fuse |
| **Domain** | Engineering: CI/CD, Pre-Commit, Release Automation, Supply-Chain, Code-Signing |
| **Date** | 2026-04-26 |
| **Author(s)** | Claude Opus 4.7 (AI-assisted, primary-source-cited research per AGENTS.md) |
| **Reviewers** | Sawmon (project maintainer) |

---

## Context

Every code-execution PR, from [Plan-001](../plans/001-session-core.md) Phase 1 on, lands through one engineering-side CI/CD, pre-commit, and release-automation surface, which this record sets.

The surface has five axes, and they are deeply coupled:

1. **CI workflow architecture** — GitHub Actions job graph, a per-OS test matrix with the TypeScript on the one Node line, 24.21 or later ([ADR-021 §Decision row 15](021-v1-toolchain-selection.md#decision)), + a native build matrix that builds the Rust programs for every platform ([ADR-021 §Decision row 1](021-v1-toolchain-selection.md#decision)), Turborepo remote-cache integration, branch protection.
2. **Pre-commit hook framework + dev-loop** — local hook runner; staged-file checks; `commitlint` + Conventional Commits configuration; engineering-side branch-naming convention disjoint from [Spec-009](../specs/009-gitflow-pr-and-diff-attribution.md)'s product-side `GitHostingAdapter` namespace.
3. **Release automation** — a custom release flow for the desktop app's installers, which carry the Rust programs, and the release manifest of [Spec-023 §Behavior 7b](../specs/023-self-host-secure-defaults.md), which lists each artifact's SHA-256. The app's own updater is `electron-updater` with its stock GitHub provider.
4. **Supply-chain hygiene** — dependency-update bot, a one-day release-age hold for npm packages and crates, secret scanning, pnpm 10 hardening.
5. **Code-signing custody** — macOS signing with a self-signed identity, Windows signing through SignPath Foundation per [ADR-018 §Decision item 5](018-windows-v1-tier-and-pty-in-the-daemon.md#decision), and the signed Linux package repository.

The five axes converge on a single GitHub-Actions workflow shape: least-privilege permissions per job, no `id-token: write` grant, since nothing publishes to npm, and one long-lived signing secret. This ADR captures all five decisions in one place because their permission-shapes, secret-shapes, and trust-paths must compose.

## Problem Statement

How should V1 ship its engineering CI/CD, pre-commit dev loop, release automation, and code-signing custody — composing into a single GitHub Actions surface — such that every code-execution PR can land, the released artifacts carry the checksums [Spec-023 §7b](../specs/023-self-host-secure-defaults.md) and the app's updater check, and `secrets.*` holds one long-lived signing secret?

### Trigger

Every code-execution PR, Plan-001 Phase 1 first, lands through these five axes, so they are set as one composed decision, because their permission-shapes, secret-shapes, and trust-paths must compose.

---

## Decision

We adopt the following five-axis configuration.

### Axis 1 — CI Workflow Architecture

**Decision:** A single `.github/workflows/ci.yml`, whose mutation job is the reusable `.github/workflows/mutation.yml` it calls, with **two separate matrices** (a per-OS test matrix and a native build matrix, one `native (<target>)` leg each on `ubuntu-latest`, `ubuntu-24.04-arm`, `macos-latest`, `macos-26-intel`, `windows-latest` and `windows-11-arm` — free on this public repository — plus the two musl targets in an `alpine` container, each building `sidekicks-daemon` with `--locked` for its target with that target's C toolchain) joined by a `ci-gate` aggregator job; **least-privilege permissions per job** (workflow default `contents: read`); **event-split concurrency** (pull requests targeting `main` cancel superseded runs, pushes to `main` queue); **Turborepo remote cache backed by the GitHub Actions cache** ([`rharkor/caching-for-turbo`](https://github.com/rharkor/caching-for-turbo), HMAC ≥32 bytes via `TURBO_REMOTE_CACHE_SIGNATURE_KEY`), **with every test-executing task non-cacheable** so a cached result can never stand in for a run that did not happen; **native compilation on each target's own runner** for the Rust programs, so no leg cross-compiles; **per-package coverage measured on an advisory job** (v8 provider, informational — deliberately absent from `ci-gate`'s `needs`, so a coverage movement cannot block a merge); **CI on `main` only**. Pushes to `main` run the standard checks and measure coverage. Pull requests targeting `main`, nightly runs and manual runs on `main` include the slow jobs (mutation testing and desktop end-to-end tests). Path filters apply on pull requests. Pushes and pull requests to `develop` skip CI. Branch protection requires `ci-gate` and `docs-corpus-gate` on `main`. `CODEOWNERS` lives at `.github/CODEOWNERS` (canonical search order: `.github/`, root, `docs/`) and names one default owner with no per-path scopes.

**Cache-poisoning and cache-key rules (load-bearing):** `--cache=local:rw,remote:r` rides every `turbo run` invocation in the cache-enabled jobs on `pull_request`, so a fork-originated run can never write the remote cache; the first write happens on a `push` to an integration branch. `remoteCache.signature` is artifact-integrity verification, not a security control — Turborepo says so itself — and the controls that actually defend the cache are GitHub withholding secrets from fork workflows, the read-only `GITHUB_TOKEN` on `pull_request`, and that switch. The shared compiler configs (`tsconfig.base.json`, `tsconfig.node.json`, `eslint.config.mjs`) sit in `globalDependencies`, because a package-relative `inputs` glob never matches above its package directory and a change to them would otherwise move no task hash at all. Neither cache-enabled job carries an `actions:` grant: the caching toolkit authenticates with the runner-injected `ACTIONS_RUNTIME_TOKEN`, never with `GITHUB_TOKEN`, and `actions: write` would permit repo-wide Actions-API writes the merge-ref scoping of cache entries does not contain. The OS is not part of Turborepo's cache key, so the day this axis adds macOS or Windows test legs, a per-OS `globalEnv` discriminator must land with them.

**Mutation testing (informational):** StrykerJS (`@stryker-mutator/core` with `@stryker-mutator/vitest-runner`, configured in `stryker.config.json`) mutates the contracts package and runs its Vitest tests against the mutants, in the jobs of `.github/workflows/mutation.yml`, which `ci.yml` calls as its `mutation` job. It has no score threshold and sits outside `ci-gate`, so it never holds a merge. It runs only on the nightly run, on pull requests into `main`, and on a manual run. A pull request into `main` mutates only the files it changed and re-tests only the mutants whose code or covering tests changed since the saved results; the nightly run and a manual run mutate every file and save the combined results. StrykerJS has no sharding, so `tools/mutation-shards.mjs` splits the contracts files into shards the job matrix runs in parallel. The crates are mutated by `cargo mutants` with `--test-tool=nextest`: a pull request into `main` with `--in-diff` against its diff, and the nightly and manual runs over the whole workspace as `--shard k/n` jobs.

**macOS runners (load-bearing):** The V1 darwin-x64 runner uses **`macos-26-intel`**, the newest x86_64 macOS label in GitHub's [runner-images list](https://github.com/actions/runner-images#available-images); the `macos-13` label is retired ([`actions/runner-images#13046`](https://github.com/actions/runner-images/issues/13046)). The V1 darwin-arm64 runner uses `macos-latest`. Axis 3's release.yml uses the same runners.

**Antithesis (single cross-product matrix `(node × os × build-target)`):** A unified matrix is mechanically simpler — one matrix definition, one set of job names, one fail-fast policy. We have headroom under GitHub's [256-job-per-workflow limit](https://docs.github.com/en/actions/reference/limits). Workflow-level `permissions: write-all` is also simpler than per-job least-privilege.

**Synthesis:** The cross-product confuses two unrelated concerns. (a) Which Node a package runs on is a _package_ concern (`engines.node` per [ADR-021 §Decision row 15](021-v1-toolchain-selection.md#decision)), not a CI matrix dimension; the daemon is a native program that runs no Node, so there is no second Node to test it under. (b) Which OS we test on is a _workflow_ concern. Cross-multiplying produces matrix legs that pretend to test "Node 24 on macOS arm64" but in reality test the same package binaries with no behavioral delta. The two-matrix split also matches the structural reality that the Rust programs' builds have zero relation to the Node version — they're bytes-on-disk produced before any JS runs. Workflow-level write permissions also negate `id-token: write` job-scoping — per [GitHub's permissions docs](https://docs.github.com/en/actions/writing-workflows/choosing-what-your-workflow-does/controlling-permissions-for-github_token), "all unspecified permissions are set to no access" only when `permissions:` is declared at job level. A broad workflow-level write grant means every job (including third-party action steps) can mint OIDC tokens or push to the repo.

### Axis 2 — Pre-Commit Hook Framework

**Decision** · [Lefthook](../../lefthook.yml) owns hook execution and protects partial staging. Format owned changes [before review](../../CONTRIBUTING.md#hooks). Its native jobs select staged paths with the doublestar matcher. ESLint, Prettier, rustfmt with child traversal disabled and Tombi check those files without rewriting or staging them. Gitleaks scans the index. Commitlint checks the message using [our configuration](../../commitlint.config.mjs). Typechecking requires the full project graph and runs separately. Keep the engineering branch shape `<type>/<topic>` distinct from [product branches](../specs/009-gitflow-pr-and-diff-attribution.md).

**Versions** · [The workspace lockfile](../../pnpm-lock.yaml) records the installed Lefthook and commitlint versions. The Lefthook package resolves its binary from the platform-specific package for the host OS and architecture.

**CI parity (cross-axis with Axis 1)** requires running format and lint commands directly. A clean CI checkout has no staged files. The JavaScript checks run in `.github/workflows/ci.yml`. The planned Rust and TOML checks are `cargo fmt --all --check` and `tombi format --check`.

**Antithesis (Husky 9.1.7):** Husky has the larger network effect — default in TypeScript starters (Next.js, t3-stack), 5× weekly downloads, highest AI-assistant familiarity. The 2 kB / no-runtime-deps profile is genuinely small. The Windows `core.hooksPath` issues are not show-stoppers — workarounds exist and are documented.

**Rationale** · Read-only jobs can run in parallel against the same reviewed content. Restricting rustfmt to the named files protects edits in unstaged child modules. Keeping a single owner for partial staging avoids competing backup and restore operations. Hook execution stays serialized across worktrees because their backup resources are shared.

### Axis 3 — Release Automation

**Decision:** A tag push publishes the desktop app with its bundled service under one semantic version. The standalone service manifest uses a monotonically increasing positive integer for `version`. Nothing publishes to npm: `@ai-sidekicks/contracts`, `@ai-sidekicks/client-sdk` and the other packages stay inside the workspace.

- **The desktop app and the release manifest ([Spec-023 §7b](../specs/023-self-host-secure-defaults.md)):** A custom workflow builds the installers: the macOS `.dmg` to install and `.zip` for updates (arm64 and x64), NSIS per user on Windows x64 and arm64, AppImage on Linux x64 and arm64, and `.deb` and `.rpm`. Each installer carries the Rust programs built for its platform on Axis 1's native build matrix — `sidekicks-daemon`, `sidekicks`, the client's `.node` and `libpdfium`, with the macOS wake helper `sidekicks-wake-helper` in the macOS app. Each Windows installer also carries the Linux runtime archives for its architecture, for glibc and for musl, with their SHA-256, the Linux release's own builds, which the daemon installs into a WSL 2 distribution for its WSL server. A manifest-assembly script emits the Spec-023 §7b schema (`version`, `released_at`, `artifacts.{platform}.{url, sha256}`), the release's checksum list. The feed is the project's GitHub Releases.

  The app and its bundled service update together through `electron-updater` 6.8.10. Its stock GitHub provider reads the update files `electron-builder` publishes and checks each download's SHA-512 against them, and the operating system's code signature decides the rest on macOS and Windows. Squirrel.Mac takes an update only when it meets the running app's designated requirement, and on Windows `electron-updater` takes an installer only when it is signed by the publisher the running app names. An older release is refused: main keeps the last version seen in `userData/updater-state-<key>.json`, and `allowDowngrade` stays off. `autoDownload` and `autoInstallOnAppQuit` are off. A download is a blockmap delta on NSIS, on the macOS zip once a previous update is cached, and on AppImage. Main waits for work to finish, stops the service before handing off the verified installer and checks the matching service on relaunch. Standalone service installs use the platform SHA-256 in the release manifest through `sidekicks daemon update`. The command follows installation ownership as described in [Spec-006](../specs/006-local-ipc-and-daemon-control.md#required-behavior).

  The `.deb` and `.rpm` packages publish to the project's signed apt and dnf repository, which a package adds on install (`signed-by=/usr/share/keyrings/…`). It is hosted on [Cloudsmith's open-source plan](https://docs.cloudsmith.com/resources/open-source-hosting-policy) ("at least 50GB of artifact data + 200GB of package delivery for free", with an attribution link required) and keeps the last ten versions; older packages stay on GitHub Releases. The project signs no package and no repository itself. Cloudsmith's own per-repository key signs each RPM on upload and the apt and dnf metadata ([Cloudsmith package signing](https://docs.cloudsmith.com/supply-chain-security/signing-keys): "you do not need to manage GPG keys or signing infrastructure yourself"; "RPM packages are signed with a GPG key upon upload"), and a `.deb` is checked through apt's signed `Release` file, as apt does, so the project holds no package or repository signing key; the package that adds the repository ships that public key as its `signed-by` keyring, and a key change follows Debian's archive-keyring dual-sign-during-rotation precedent. A `.deb` or `.rpm` install is the package manager's to update and never runs `electron-updater`'s Debian or RPM updater, which installs with `--allow-unauthenticated` and would bypass the repository's signature.

  Not shipped: Snap and Flatpak (AppImage, `.deb` and `.rpm` already reach every mainstream distribution); 32-bit Windows, which Electron 44 does not publish. Out of scope for one user: the MSI installer, which exists for an organization's deployment tools, and staged rollouts (`stagingPercentage`), which protect a population of users.

The release workflow, `.github/workflows/release.yml`, which [Plan-020](../plans/020-desktop-app-and-renderer.md) T-020r-6-4 creates, is `workflow_dispatch`-only until the first release.

**Antithesis (a release tool — semantic-release, changesets or `release-please`):** [semantic-release](https://semantic-release.gitbook.io/semantic-release/recipes/ci-configurations/github-actions), [changesets](https://github.com/changesets/changesets) and [`release-please`](https://github.com/googleapis/release-please-action) each version a monorepo's packages and open or cut its releases; adopting one would hand versioning to a maintained tool.

**Synthesis:** Each of them versions and publishes npm packages, and the project publishes none. The one surface is the installers and the release manifest (Spec-023 §7b), which come from the manifest-assembly script in a custom workflow that a tag push starts, so a release tool would version nothing the workflow does not already carry.

### Axis 4 — Supply-Chain Hygiene

**Decision (3 sub-axes):**

1. **Dependency updates** — [Renovate](https://docs.renovatebot.com/) primary. An npm release waits pnpm's one-day hold (pnpm 10 hardening, below). Cargo applies the same hold when resolving new registry crate versions through `registry.global-min-publish-age`, and Renovate applies it to direct crate updates through `minimumReleaseAge`. `cargo deny check advisories` flags a crate with a RustSec advisory. [Socket.dev](https://docs.socket.dev/docs/socket-for-github) GitHub App as adjunct for PR-time malicious-version analysis (`shai-hulud-scan` family detectors). Dependabot deferred (lacks first-class minimum-release-age).
2. **Secret scanning** — GitHub native secret scanning + push protection (free in public repos per [GitHub Advanced Security overview](https://docs.github.com/en/get-started/learning-about-github/about-github-advanced-security)) + [Gitleaks v8.30.1](https://github.com/gitleaks/gitleaks) (MIT) as pre-commit + CI-side adjunct. **Version v8.30.1** pinned in [`.github/workflows/gitleaks.yml`](../../.github/workflows/gitleaks.yml) (`env.GITLEAKS_VERSION` honored by `gitleaks-action@v2.3.9` per [`src/index.js`](https://github.com/gitleaks/gitleaks-action/blob/v2.3.9/src/index.js)). This separate check runs on pushes and pull requests to `main`. The local hook runs the Gitleaks version the developer installed per [CONTRIBUTING.md §Hooks](../../CONTRIBUTING.md#hooks). **Canonical config schema:** singular `[allowlist]` block — chosen over plural `[[allowlists]]` (introduced in [v8.25.0](https://github.com/gitleaks/gitleaks/releases/tag/v8.25.0)) for cross-version compatibility and audit traceability; plural-form migration is deferred to the next gitleaks major version bump. [TruffleHog](https://github.com/trufflesecurity/trufflehog) declined — AGPL-3.0 license conflicts with [ADR-019](019-v1-deployment-model-and-oss-license.md) Apache-2.0 stance for downstream self-hosters.
3. **pnpm 10 hardening** — `minimumReleaseAge: 1440` (1 day) AND `blockExoticSubdeps: true` in `pnpm-workspace.yaml` from V1 day 1, opting into [pnpm 11's defaults](https://github.com/pnpm/pnpm/releases) ahead of the upgrade. A fix needed now is named in `minimumReleaseAgeExclude`.

**Antithesis (single bot — Dependabot only):** "Two PR-author bots is twice the noise. Dependabot is GitHub-native and zero-config."

**Synthesis:** In the post-Shai-Hulud era — [Unit 42](https://unit42.paloaltonetworks.com/npm-supply-chain-attack/) confirmed 1700+ packages affected across four waves Sept 2025 → Feb 2026; [CISA issued a widespread-supply-chain-compromise alert 2025-09-23](https://www.cisa.gov/news-events/alerts/2025/09/23/widespread-supply-chain-compromise-impacting-npm-ecosystem) — release cooldown is the controlling defense for transitive package compromise. Dependabot does not provide minimum-release-age; the "zero-config" framing trades a real defense for an aesthetic preference. Socket.dev adds runtime analysis Renovate cannot do. Renovate (release cadence + catalog-awareness) and Socket.dev (PR-time malicious-version detection) cover orthogonal failure modes, not redundant ones.

### Axis 5 — Code-Signing Custody

**Decision (4 sub-axes):** The signed set is the app, `sidekicks-daemon`, `sidekicks`, `sidekicks-wake-helper`, the client's `.node` and `libpdfium`: each file for macOS is signed with codesign and the hardened runtime inside the bundle, and each file for Windows through SignPath.

1. **macOS** — Every macOS build published for other people is signed with the project's own self-signed code-signing identity (the person's own builds carry their Apple Development identity), held as a release secret, with the same bundle identifier on every build. Squirrel.Mac accepts an update only when it satisfies the running app's designated requirement; a self-signed identity's requirement names the certificate, which every later build meets, while an ad-hoc signature's is a `cdhash` only that exact build meets. So one-press update works, and the privacy permissions, which follow the designated requirement ([TN2206: macOS Code Signing In Depth](https://developer.apple.com/library/archive/technotes/tn2206/_index.html)), stay granted across updates. A login-keychain item does not follow it alone: it also keeps a partition list, and macOS gives self-signed code the partition `cdhash:<hash of that build>` (Apple's [`securityd/src/clientid.cpp`](https://github.com/apple-oss-distributions/Security/blob/main/securityd/src/clientid.cpp)), so an item one build wrote in its own process asks again at the next; the daemon therefore reads and writes its keychain items through Apple's `security` tool, whose partition every build shares ([ADR-020 §The Credential Store](./020-cli-identity-key-storage-custody.md#the-credential-store)). The app is not notarized, so the first launch of a copy on another Mac takes Gatekeeper's one-time Open Anyway (System Settings › Privacy & Security); nothing in the update path asks again. The identity is the one long-lived signing secret in `secrets.*`.
2. **Windows** — [SignPath Foundation](https://signpath.org)'s free open-source program, per [ADR-018 §Decision item 5](018-windows-v1-tier-and-pty-in-the-daemon.md#decision). The release workflow applies for it and submits the signed set's Windows files — the Electron app, `sidekicks-daemon`, `sidekicks`, the client's `.node` and `libpdfium` — to one signing step. "The code signing certificate is issued to SignPath Foundation" ([signpath.org/terms](https://signpath.org/terms)), which holds the key, so Windows names SignPath Foundation as the publisher, and one publisher pools SmartScreen reputation across every Windows binary ([ADR-018 §Decision item 6](018-windows-v1-tier-and-pty-in-the-daemon.md#decision)). If SignPath finds the project ineligible, the choice goes back to the person and nothing in this axis changes silently. **OV or EV is not the lever**: Microsoft's [SmartScreen reputation documentation](https://learn.microsoft.com/en-us/windows/security/threat-protection/microsoft-defender-smartscreen/smartscreen-reputation) (updated 2026-08-17) says of the EV bypass that "this behavior no longer exists".
3. **Linux** — the AppImage updates through `electron-updater`'s SHA-512 check (Axis 3). The `.deb` and `.rpm` packages are covered by the signed apt and dnf repository (Axis 3).
4. **Rotation procedure** — `CODEOWNERS` carries a single default owner and no per-path scope, so nothing in the repository would enforce a separate reviewer for the release workflow T-020r-6-4 creates; with one maintainer, a per-path rule would name the same person twice. Per-path scoping is what a second maintainer buys, and it lands with them.

---

## Alternatives Considered

Per Type 1 treatment, alternatives are listed with brief rejection rationales. Per-option steel-mans appear inline above where load-bearing.

### Axis 1 alternatives

- **Single cross-product matrix `(node × os × build-target)`** (rejected — confuses package-level Node tier with workflow-level OS axis; produces matrix legs with no behavioral delta).
- **Workflow-level `permissions: write-all`** (rejected — broad write grant means every job can mint OIDC tokens; violates least-privilege).
- **Vercel hosted Turborepo Remote Cache** (rejected on the relicensing risk [ADR-021 §Decision row 3](021-v1-toolchain-selection.md#decision) names — a GitHub-Actions-cache artifact is not held by a vendor who can relicense the service out from under it).
- **Enumerate every matrix-leg name in branch protection** (rejected — matrix-leg names embed strategy values; renaming or adding a leg silently bypasses protection per [GitHub Community Discussion #26822](https://github.com/orgs/community/discussions/26822)).

### Axis 2 alternatives

- **[Husky 9.1.7](https://typicode.github.io/husky/)** (rejected — no parallel primitive, ~200 ms Node startup per task on cold cache, four open Windows/pnpm bugs sharing the same root cause).
- **[simple-git-hooks 2.13.1](https://github.com/toplenboren/simple-git-hooks)** (rejected — no documented monorepo or parallel-hook support).
- **[`pre-commit` 4.6.0 (Python)](https://pre-commit.com/)** (rejected — Python `>=3.10` interpreter prerequisite is a separate install path on Windows; per-machine Python version skew becomes a CI-vs-local divergence vector; refuses to install if `core.hooksPath` is set per [pre-commit's `install_uninstall.py`](https://github.com/pre-commit/pre-commit/blob/main/pre_commit/commands/install_uninstall.py)).
- **Including `style` in `type-enum`** was rejected. Format before review and use `chore(format)` for a dedicated formatting change.

### Axis 3 alternatives

- **[semantic-release](https://semantic-release.gitbook.io/semantic-release/recipes/ci-configurations/github-actions)** (rejected — versions and publishes npm packages, of which the project has none; cannot emit Spec-023 §7b's graph-aware manifest schema).
- **[changesets](https://github.com/changesets/action)** (rejected — versions and publishes npm packages, of which the project has none).
- **[`release-please`](https://github.com/googleapis/release-please-action) in manifest mode** (rejected — its release PRs version npm packages, and the one release surface is the installers and the manifest a tag push builds).

### Axis 4 alternatives

- **Dependabot only** (rejected — no first-class minimum-release-age; insufficient defense against post-publish-malicious-version compromise families).
- **TruffleHog v3.95+** (rejected — AGPL-3.0 license raises legal-review friction with downstream self-hosters; revisit if false-positive rate becomes operationally painful).
- **pnpm 10 defaults (`minimumReleaseAge: 0`, `blockExoticSubdeps: false`)** (rejected — forfeits documented attack surface that pnpm itself names as the top supply-chain hardening).

### Axis 5 alternatives

- **An [Apple Developer Program](https://developer.apple.com/programs/enroll/) membership** (not adopted — a paid yearly membership the project does not buy; the self-signed identity keeps one-press update and the granted permissions, and a copy opened on another Mac takes Gatekeeper's one-time Open Anyway).
- **Self-signed publisher certificate (Windows)** (rejected — Microsoft SmartScreen page classifies as "strong block — same behavior as unsigned").
- **Ad-hoc signing on macOS** (rejected — an ad-hoc signature's designated requirement is a `cdhash` only that exact build meets, so Squirrel.Mac refuses every update).
- **Azure Artifact Signing, or a bought OV or EV certificate (Windows)** (not adopted — each costs money every year, and SignPath Foundation's free open-source program signs the same binaries; a bought certificate is one of the paths the person is offered if SignPath finds the project ineligible).
- **Microsoft Store distribution** (not adopted — SignPath signing keeps the NSIS installer's own one-press update; the Store is one of the paths the person is offered if SignPath finds the project ineligible).

---

## Failure Mode Analysis

| # | Scenario | Likelihood | Impact | Detection | Mitigation |
| --- | --- | --- | --- | --- | --- |
| **F-1** | **Trivy-style PAT theft via `pull_request_target` (axis 4 / axis 5).** Per the [Trivy 2026-03 incident](https://github.com/aquasecurity/trivy/discussions/10462), a `pull_request_target` workflow exploited to steal a PAT, the stolen credential later shipping a credential stealer through the vendor's own release workflow and action tags. | Low–Medium | Critical | GitHub Audit Log shows PAT use from anomalous IP. | **No long-lived secrets in `secrets.*`** for signing operations. `pull_request_target` workflows scoped to `permissions: read-all`. CI workflows sit under `CODEOWNERS`, which names one default owner; a dedicated security owner for them arrives with a second maintainer. |
| **F-2** | **Shai-Hulud-class transitive compromise (axis 4).** [Unit 42 documented 1700+ packages affected Sept 2025 → Feb 2026](https://unit42.paloaltonetworks.com/npm-supply-chain-attack/) across four waves; transitive deps silently switch to malicious versions. | Medium (active threat) | High | pnpm's `minimumReleaseAge` holds back a version published within the day; Socket.dev `shai-hulud-scan` flags PR; `pnpm install` fails with `blockExoticSubdeps: true` if a transitive switches to git-tarball URL. | **`minimumReleaseAge: 1440` + `blockExoticSubdeps: true`** in `pnpm-workspace.yaml` from V1 day 1. Cargo applies the same one-day hold when resolving new registry crate versions through `registry.global-min-publish-age`. Renovate applies it to direct crate updates through `minimumReleaseAge`, and `cargo deny check advisories` flags a crate with a RustSec advisory. Socket.dev GitHub App for PR-time malicious-version analysis. `minimumReleaseAgeExclude` runbook for emergency CVE patches. |
| **F-3** | **SignPath Foundation finds the project ineligible, or withdraws it (axis 5).** Windows installers would then carry no signature, and SmartScreen blocks an unsigned file at install. | Low | Medium | SignPath's answer to the release workflow's application; a failed signing step in the release run. | The choice goes back to the person with the remaining paths (the Microsoft Store, a bought certificate, or unsigned with SmartScreen's block) per [ADR-018 §Failure Mode Analysis](018-windows-v1-tier-and-pty-in-the-daemon.md#failure-mode-analysis); nothing in the release workflow changes until they choose. Certificate class is not the lever — reputation accrues by publisher and file hash for OV and EV alike. |
| **F-4** | **A runner label is retired (axis 1, 3).** GitHub retires runner labels, as it retired `macos-13` per [`actions/runner-images#13046`](https://github.com/actions/runner-images/issues/13046). Workflows referencing a retired label fail at job start. | Medium | Medium (build outage) | Workflow logs show "this image is deprecated"; jobs fail to schedule. | **`macos-26-intel` is the V1 darwin-x64 runner**, the newest x86_64 macOS label GitHub lists. Re-evaluate when its deprecation is announced. |
| **F-5** | **Husky-class hook regeneration overwrites committed config (axis 2 — N/A under chosen design).** Listed for completeness: [#1574](https://github.com/typicode/husky/issues/1574) / [#1576](https://github.com/typicode/husky/issues/1576) / [#1387](https://github.com/typicode/husky/issues/1387) / [#1398](https://github.com/typicode/husky/issues/1398) describe `pnpm install` regenerating `.husky/_` and overwriting committed hooks. | N/A under lefthook | Would be Medium | Diff on `.husky/_` after `pnpm install`. | **Mitigation by tool choice** — lefthook does not use the `prepare`-script-regenerates-`.husky/_` pattern. Trigger detection only if we ever migrate back to Husky. |

---

## Reversibility Assessment

ADR-022 is **Type 1 (two-way door) until the first signed release** because, before it:

- No signed binary has shipped to anyone;
- No install takes updates from the release feed;
- Configuration changes to `.github/workflows/*.yml`, `lefthook.yml`, `commitlint.config.mjs`, `pnpm-workspace.yaml` are reversible in a single PR.

### Per-axis time-fuse

The five axes have different reversibility profiles, and **axes 3 and 5 flip from Type 1 to Type 2 the moment V1 ships its first signed release.**

| Axis | Reversibility today (Type 1) | Time-fuse to Type 2 | Migration path if reversed |
| --- | --- | --- | --- |
| **1 — CI workflow** | Hours (rewrite `ci.yml` + branch-protection rule) | Stays Type 1 — workflow surgery is always reversible. | Replace `.github/workflows/*.yml`; update branch-protection rules; ensure `ci-gate` semantics preserved. |
| **2 — Pre-commit** | Hours (swap `lefthook.yml` for `husky.config`; update onboarding doc) | Stays Type 1 — local dev tooling, no installed-user impact. | Migrate to Husky (or other) by adding `prepare` script + per-hook shell script; commit lock-file changes. |
| **3 — Release automation** | Days now; **flips to Type 2 after first signed release** — replacing the release workflow means keeping installed apps on an update feed they read. | First signed Spec-023 §7b release. | Pre-flip: rewrite workflow + manifest assembly. Post-flip: the new feed reaches installed apps only through a release they take from the current one. |
| **4 — Supply-chain** | Hours–days (config-only change in `renovate.json`, `pnpm-workspace.yaml`, action versions) | Stays Type 1 — supply-chain hygiene is policy, reversible by config. | Replace bot configs; update `.gitleaks.toml`. |
| **5 — Code-signing custody** | Days now; **flips to Type 2 after first signed release** — rotating the signing identity after installs exist resets SmartScreen reputation. | First signed Spec-023 §7b release. | Pre-flip: provision a new self-signed macOS identity / SignPath project identity; ceremony cost ~hours. Post-flip: owner approval through the default `CODEOWNERS` entry. |

**Point of no return:** First signed V1 release lands publicly. After that point, a change to axis 3 or axis 5 tooling that affects the signing identity or the update feed reaches installed apps only through a release they already take.

---

## Consequences

### Positive

- Every code-execution PR, from [Plan-001](../plans/001-session-core.md) Phase 1 on, lands through one CI, hook and release surface.
- One long-lived signing secret in `secrets.*`, the self-signed macOS identity; Windows signing happens at SignPath Foundation, which holds its own key.
- [ADR-018 §Decision items 5–6](018-windows-v1-tier-and-pty-in-the-daemon.md#decision) compose cleanly: the native build matrix is shared between Axis 1's CI and Axis 3's release; one SignPath Foundation step signs the signed set's Windows files for SmartScreen reputation pooling.
- [ADR-021 §Decision row 15](021-v1-toolchain-selection.md#decision)'s one Node line holds — release CI, the desktop and the TypeScript packages run Node 24.21 or later, and the Rust programs need no Node.

### Negative (accepted trade-offs)

- **Two signing custodies for V1.** The self-signed macOS identity (a release secret) and SignPath Foundation's certificate (held by SignPath; the signed set's Windows files). Each has a distinct rotation procedure. Mitigation: each is single-purpose, exercised by a single small workflow step.
- **Turborepo Remote Cache operational cost.** The cache is backed by the GitHub Actions cache through `rharkor/caching-for-turbo`, with HMAC ≥32 bytes (`TURBO_REMOTE_CACHE_SIGNATURE_KEY`): no service to host and no bill, at the price of the Actions cache's own eviction and size limits, which a dedicated cache service would not impose.
- **lefthook smaller ecosystem footprint than Husky.** ~5× smaller weekly downloads → fewer Stack-Overflow / AI-training-data hits when debugging unusual configs. Mitigated by lefthook being out-of-band for hook-script content (commands are language-agnostic shell invocations).
- **The one-day release-age hold blocks brand-new npm packages and crates for 24 hours.** Mitigated for npm via `minimumReleaseAgeExclude` for named CVE-fix versions; a runbook step is required when an emergency patch lands.

### Unknowns

- **pnpm 11 GA date.** Once [pnpm 11](https://github.com/pnpm/pnpm/releases) is stable, the `packageManager` pin moves and our V1-day-1 hardening flags become defaults (no behavioral change).

---

## Re-Evaluation Triggers

Per axis, the conditions that force a fresh look at this ADR:

- **Axis 1 — CI workflow.** (1) A deprecation announcement for `macos-26-intel`. (2) GitHub Actions adds free public-repo arm64 Linux runners (`ubuntu-24.04-arm` pricing change). (3) Turborepo deprecates the v8 remote-cache HTTP API, or `rharkor/caching-for-turbo` becomes unmaintained, or turbo 3.x lands — 2.9.6 warns that `futureFlags.longerSignatureKey` becomes fatal there, and the fork-safe empty-key degradation this wiring relies on expires with it.
- **Axis 2 — Pre-commit.** (1) Husky 10 (or successor) ships a fix for the four pnpm/Windows hook-regeneration bugs ([#1574](https://github.com/typicode/husky/issues/1574), [#1576](https://github.com/typicode/husky/issues/1576), [#1387](https://github.com/typicode/husky/issues/1387), [#1398](https://github.com/typicode/husky/issues/1398)) AND adds first-class parallel hooks. (2) Lefthook changes how it selects or distributes platform binaries.
- **Axis 3 — Release automation.** (1) Spec-023 changes §Behavior 7b's manifest schema. (2) ADR-021 moves the toolchain pin or the workspace's Node floor, which the release CI follows.
- **Axis 4 — Supply-chain.** (1) Renovate self-host operational cost becomes prohibitive (switch to Dependabot fallback). (2) GitHub native secret-scanning custom-pattern free-tier expansion (revisit paid Secret Protection). (3) TruffleHog re-licenses or AGPL-incompatibility friction downstream is resolved differently.
- **Axis 5 — Code-signing.** (1) SignPath Foundation finds the project ineligible or withdraws it — the choice goes back to the person ([ADR-018 §Tripwires](018-windows-v1-tier-and-pty-in-the-daemon.md#tripwires-revisit-triggers) item 2).

---

## References

### Research Conducted

Primary sources behind each axis. All fetches dated 2026-04-26 unless a row carries its own fetch date.

#### Axis 1 — CI workflow

| Source | Type | Key Finding | URL/Location |
| --- | --- | --- | --- |
| GitHub Actions — Control workflow concurrency | Documentation | Concurrency: at most one running and one pending job per group; pending canceled on new arrival. | <https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency> |
| GitHub Actions — Reference: limits | Documentation | Matrix max 256 jobs/workflow; max 6 h per job; max 35 days/run. | <https://docs.github.com/en/actions/reference/limits> |
| GitHub Actions — Running variations of jobs (matrix) | Documentation | `strategy.matrix.include`/`exclude`, `max-parallel`, `fail-fast` semantics. | <https://docs.github.com/en/actions/writing-workflows/choosing-what-your-workflow-does/running-variations-of-jobs-in-a-workflow> |
| GitHub Actions — Controlling permissions for `GITHUB_TOKEN` | Documentation | When `permissions` declared, all unspecified scopes set to no-access (except `metadata`); private-repo default no-access. | <https://docs.github.com/en/actions/writing-workflows/choosing-what-your-workflow-does/controlling-permissions-for-github_token> |
| GitHub Docs — About code owners | Documentation | CODEOWNERS search order: `.github/`, root, `docs/`; gitignore-style patterns; max 3 MB. | <https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/customizing-your-repository/about-code-owners> |
| `actions/runner-images#13045` (macOS 15 Intel) | GitHub-issue | `macos-15-intel` is the _last_ x86_64 macOS runner; supported until August 2027. | <https://github.com/actions/runner-images/issues/13045> |
| `actions/runner-images` README, Available Images (read 2026-10-13) | Documentation | macOS 26 x64 is listed with the labels `macos-latest-large`, `macos-26-intel` and `macos-26-large`; macOS 15 x64 with `macos-15-large` and `macos-15-intel`. | <https://github.com/actions/runner-images#available-images> |
| `actions/runner-images#13046` (macOS 13 deprecation) | GitHub-issue | `macos-13` runner image fully deprecated 2025-12-04. | <https://github.com/actions/runner-images/issues/13046> |
| Turborepo — Remote Caching | Documentation | HMAC-SHA256 signatures on artifacts; `remoteCache.signature: true` + `TURBO_REMOTE_CACHE_SIGNATURE_KEY`. | <https://turborepo.dev/docs/core-concepts/remote-caching> |
| `ducktors/turborepo-remote-cache` | Documentation | Open-source S3-backed implementation of Turborepo Remote Cache HTTP API. | <https://github.com/ducktors/turborepo-remote-cache> |
| `pnpm/action-setup` | Documentation | v6 (latest stable major); `cache: true` caches pnpm store + post-action `pnpm store prune`. | <https://github.com/pnpm/action-setup> |
| pnpm — Continuous Integration | Documentation | Canonical CI pattern: `pnpm/action-setup` + `actions/setup-node` `cache: 'pnpm'`. | <https://pnpm.io/continuous-integration> |
| `cross-rs/cross` README | Documentation | "MSVC and Apple Darwin targets, which we cannot ship pre-built images of." | <https://github.com/cross-rs/cross> |
| Electron — Native Node Modules | Documentation | "Electron has a different application binary interface (ABI) from a given Node.js binary." | <https://www.electronjs.org/docs/latest/tutorial/using-native-node-modules> |
| GitHub Community Discussion #26822 — matrix branch protection | GitHub-issue | Aggregator-job pattern (`if: always()`, `needs:`-shell-check) is canonical for matrix branch protection. | <https://github.com/orgs/community/discussions/26822> |
| GitHub Docs — Required status checks (branch protection) | Documentation | Matrix-leg names embed strategy values; renaming silently bypasses protection. | <https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/managing-a-branch-protection-rule> |

#### Axis 2 — Pre-commit framework + dev-loop

| Source | Type | Key Finding | URL/Location |
| --- | --- | --- | --- |
| Husky homepage | Documentation | Uses Git's `core.hooksPath`; 2 kB gzipped, no deps; cross-platform. | <https://typicode.github.io/husky/> |
| Husky `package.json` (raw) | Documentation | Latest `"version": "9.1.7"`; `"engines": {"node": ">=18"}`; MIT. | <https://raw.githubusercontent.com/typicode/husky/main/package.json> |
| `typicode/husky#1574` (cross-platform `core.hooksPath` + prepare conflict) | GitHub-issue | `prepare: husky` regenerates `.husky/_` overwriting committed hooks. | <https://github.com/typicode/husky/issues/1574> |
| `typicode/husky#1576` (Windows `core.hooksPath` empty post-init) | GitHub-issue | Windows + Git 2.41 + Husky 9.1.7 unresolved. | <https://github.com/typicode/husky/issues/1576> |
| `typicode/husky#1387` (pnpm prepare-script overwrite) | GitHub-issue | Windows 11 + pnpm 8.14: `husky init` replaces existing `prepare`. | <https://github.com/typicode/husky/issues/1387> |
| `typicode/husky#1398` (pnpm install regenerates hooks) | GitHub-issue | `pnpm install` re-runs `prepare` and overwrites committed hooks. | <https://github.com/typicode/husky/issues/1398> |
| Lefthook releases | Documentation | Latest stable v2.1.6 (2026-04-16); active 2.1.x stream. | <https://github.com/evilmartians/lefthook/releases> |
| Lefthook README (raw) | Documentation | Single dependency-free Go binary; npm/gem/pipx/go install paths; parallel + glob/regexp + sub-dir + tags + Docker. | <https://raw.githubusercontent.com/evilmartians/lefthook/master/README.md> |
| Lefthook configuration docs | Documentation | Job selection, parallelism and staged paths. | <https://github.com/evilmartians/lefthook/blob/master/docs/configuration.md> |
| Lefthook install docs | Documentation | "Standalone, no-deps binary"; `lefthook self-update`. | <https://lefthook.dev/install/> |
| `simple-git-hooks` | Documentation | v2.13.1 (2025-07-31); zero deps; no monorepo / parallel support documented. | <https://github.com/toplenboren/simple-git-hooks> |
| `pre-commit` (Python) homepage | Documentation | v4.6.0; auto-builds language toolchains; requires Python `>=3.10`. | <https://pre-commit.com/> |
| `pre-commit` install_uninstall.py | Documentation | "Cowardly refusing to install hooks with `core.hooksPath` set." | <https://github.com/pre-commit/pre-commit/blob/main/pre_commit/commands/install_uninstall.py> |
| commitlint releases | Documentation | Latest v20.5.2 (2026-04-25); v20.5.0 added explicit `!` breaking-change marker handling. | <https://github.com/conventional-changelog/commitlint/releases> |
| commitlint configuration docs | Documentation | Config files; rule shape `[severity, applicability, allowedValues]`; multi-scope delimiters. | <https://commitlint.js.org/reference/configuration.html> |
| commitlint rules reference | Documentation | `@commitlint/config-conventional` default `type-enum` (11 types incl. `style`); default `header-max-length: 72`. | <https://commitlint.js.org/reference/rules.html> |
| Conventional Commits 1.0.0 | RFC | Mandatory `feat`/`fix`; `!` before `:` OR `BREAKING CHANGE:` footer; spec silent on revert/merge. | <https://www.conventionalcommits.org/en/v1.0.0/> |

#### Axis 3 — Release automation

| Source | Type | Key Finding | URL/Location |
| --- | --- | --- | --- |
| npm Docs — Trusted Publishers | Documentation | Requires npm CLI ≥11.5.1, Node ≥22.14.0; `id-token: write`; provenance auto-emitted. | <https://docs.npmjs.com/trusted-publishers/> |
| npm Docs — Generating Provenance Statements | Documentation | Trusted Publishing → no `--provenance` flag needed; `npm audit signatures` for verify. | <https://docs.npmjs.com/generating-provenance-statements/> |
| GitHub Changelog — npm Trusted Publishing GA | Vendor-announcement | OIDC trusted publishing GA 2025-07-31. | <https://github.blog/changelog/2025-07-31-npm-trusted-publishing-with-oidc-is-generally-available/> |
| `npm/provenance` repo | Documentation | npm provenance = SLSA in-toto attestation in Sigstore bundle (v0.1/v0.2). | <https://github.com/npm/provenance> |
| semantic-release GitHub Actions recipe | Documentation | Permissions `contents`/`issues`/`pull-requests`/`id-token: write`; OIDC for Trusted Publishing. | <https://semantic-release.gitbook.io/semantic-release/recipes/ci-configurations/github-actions> |
| `changesets/action` README | Documentation | v1.7.0 (2026-02-12); README's only auth path is `NPM_TOKEN`; no native OIDC. | <https://github.com/changesets/action> |
| `changesets/action#515` (split-workflow OIDC ask) | GitHub-issue | Open issue: action conflates version-PR + publish; OIDC needs dedicated publish file. | <https://github.com/changesets/action/issues/515> |
| `release-please-action` README | Documentation | v5.0.0 (2026-04-22); two-step pattern: release-PR job + downstream `if: release_created` publish. | <https://github.com/googleapis/release-please-action> |
| `release-please` manifest releaser docs | Documentation | Single `release-please-config.json` + `.release-please-manifest.json`; per-package overrides. | <https://github.com/googleapis/release-please/blob/main/docs/manifest-releaser.md> |
| Trivy supply-chain compromise (2026-03 PAT theft) | Vendor-announcement | `pull_request_target` exploited to steal PAT and inject credential stealer; precedent for OIDC-only signing. | <https://github.com/aquasecurity/trivy/discussions/10462> (timeline detail in the Axis 5 row `Trivy 2026-03 incident`) |

#### Axis 4 — Supply-chain hygiene

| Source | Type | Key Finding | URL/Location |
| --- | --- | --- | --- |
| pnpm settings reference | Documentation | `minimumReleaseAge` (v10.16); `blockExoticSubdeps` (v10.26); `allowBuilds` replaces `onlyBuiltDependencies`. | <https://pnpm.io/settings> |
| pnpm releases | Documentation | pnpm 10.33.2 (2026-04-23); 11.0.0-rc.5 flips `minimumReleaseAge: 1440` + `blockExoticSubdeps: true` defaults. | <https://github.com/pnpm/pnpm/releases> |
| pnpm "Protecting Our Newsroom" blog | Vendor-announcement | Seattle Times pilot: layered defenses (`strictDepBuilds` + `onlyBuiltDependencies` + `minimumReleaseAge` + `trustPolicy: no-downgrade`). | <https://pnpm.io/blog/2025/12/05/newsroom-npm-supply-chain-security> |
| Unit 42 Shai-Hulud writeup | Audit-report | First published 2025-09-17; multiple waves through Feb 2026; 1700+ packages affected. | <https://unit42.paloaltonetworks.com/npm-supply-chain-attack/> |
| CISA Shai-Hulud alert | Vendor-announcement | Widespread-supply-chain-compromise alert 2025-09-23. | <https://www.cisa.gov/news-events/alerts/2025/09/23/widespread-supply-chain-compromise-impacting-npm-ecosystem> |
| Dependabot pnpm catalogs GA | Vendor-announcement | pnpm-workspace catalog support GA 2025-02-04. | <https://github.blog/changelog/2025-02-04-dependabot-now-supports-pnpm-workspace-catalogs-ga/> |
| Renovate npm catalog issue #30079 | GitHub-issue | pnpm catalog support added; closed via renovatebot/renovate PR-#33376. | <https://github.com/renovatebot/renovate/issues/30079> |
| Renovate npm catalog bug #37485 | GitHub-issue | When `shared-workspace-lockfile = false`, catalog updates fail to propagate; `postUpgradeTasks` workaround. | <https://github.com/renovatebot/renovate/issues/37485> |
| Socket.dev `socket-for-github` docs | Documentation | PR-time analysis of new deps; install-script + telemetry + native-code + typosquat detection. | <https://docs.socket.dev/docs/socket-for-github> |
| Socket.dev scans risk taxonomy | Documentation | Vulnerability + supply-chain risks (malware, typosquatting, obfuscation, network/shell access, ownership). | <https://docs.socket.dev/docs/scans> |
| Socket.dev `shai-hulud-scan` CLI | Documentation | Supports package-lock.json, yarn.lock, pnpm-lock.yaml; post-publish-malicious-version detection. | <https://socket.dev/npm/package/shai-hulud-scan> |
| GitHub secret scanning custom patterns docs | Documentation | Custom-pattern definition: name + regex; push-protection enablement; per-repo 100, per-org 500 limits. | <https://docs.github.com/en/code-security/secret-scanning/using-advanced-secret-scanning-and-push-protection-features/custom-patterns/defining-custom-patterns-for-secret-scanning> |
| GitHub Advanced Security overview | Documentation | Code/secret scanning + push protection enabled free for public repos; custom patterns require paid Secret Protection. | <https://docs.github.com/en/get-started/learning-about-github/about-github-advanced-security> |
| GitHub Secret Protection / Code Security launch | Vendor-announcement | 2025-03-04: Secret Protection $19/committer/mo; Code Security $30/committer/mo (split available to GitHub Team plan). | <https://github.blog/changelog/2025-03-04-introducing-github-secret-protection-and-github-code-security/> |
| GitHub secret scanning push-protection custom patterns GA | Vendor-announcement | Custom patterns in push protection GA 2025-08-19. | <https://github.blog/changelog/2025-08-19-secret-scanning-configuring-patterns-in-push-protection-is-now-generally-available/> |
| Gitleaks repo | Documentation | v8.30.1 (2026-03-21); MIT; pre-commit + composite rules + SARIF → GitHub Advanced Security. | <https://github.com/gitleaks/gitleaks> |
| TruffleHog repo | Documentation | v3.95.2 (2026-04-21); AGPL-3.0; >700 detectors with active API verification. | <https://github.com/trufflesecurity/trufflehog> |

#### Axis 5 — Code-signing custody

| Source | Type | Key Finding | URL/Location |
| --- | --- | --- | --- |
| Microsoft — Artifact Signing FAQ | Documentation | Rebranded canonical product (resource provider `Microsoft.CodeSigning`); FIPS 140-2 L3; eligibility USA/Canada/EU/UK orgs + USA/Canada individuals; Free/Trial subs cannot register. | <https://learn.microsoft.com/en-us/azure/artifact-signing/faq> |
| SignPath Foundation terms | Documentation | Free code signing for open-source projects: OSI license "without commercial dual-licensing for all components", no proprietary components, actively maintained, already released, a published code-signing policy; "The code signing certificate is issued to SignPath Foundation. This means that SignPath Foundation is the publisher of the OSS project." | <https://signpath.org/terms> |
| Cloudsmith open-source hosting policy | Documentation | "at least 50GB of artifact data + 200GB of package delivery for free", attribution link required; hosts the signed apt and dnf repository. | <https://docs.cloudsmith.com/resources/open-source-hosting-policy> |
| Microsoft — Artifact Signing trust models | Documentation | Public Trust certs from Microsoft Identity Verification Root CA 2020; supports Win32/Smart App Control/`/INTEGRITYCHECK`/VBS enclaves. | <https://learn.microsoft.com/en-us/azure/artifact-signing/concept-trust-models> |
| Microsoft — Artifact Signing pricing | Documentation | $9.99/mo for 5,000 sigs + 1 cert profile; $99.99/mo for 100,000 sigs + 10 profiles. | <https://azure.microsoft.com/en-us/pricing/details/artifact-signing/> |
| Microsoft Learn — SmartScreen reputation for Windows app developers | Documentation | "SmartScreen reputation is per file hash — every new build of your app starts with zero reputation." (2026-04-17 update) | <https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation> |
| `Azure/artifact-signing-action#128` | GitHub-issue | 2026-03-21/23 silent CA migration `EOC CA 02` → `AOC CA 03` triggered SmartScreen warnings on identical-config builds. | <https://github.com/Azure/artifact-signing-action/issues/128> |
| Apple Developer Program — Enroll | Documentation | The membership costs $99/yr. | <https://developer.apple.com/programs/enroll/> |
| GitHub Docs — Configuring OpenID Connect in Azure | Documentation | OIDC flow GitHub Actions JWT → Microsoft Entra federated credential (sub-claim binds repo + workflow + environment). | <https://docs.github.com/actions/deployment/security-hardening-your-deployments/configuring-openid-connect-in-azure> |
| Microsoft Learn — Authenticate to Azure from GitHub Actions by OIDC | Documentation | Trust setup: Entra app registration → service principal → role assignment + federated credential. | <https://learn.microsoft.com/en-us/azure/developer/github/connect-from-azure-openid-connect> |
| CA/Browser Forum — Code Signing Baseline Requirements | RFC | Effective 2023-06-01: code-signing keys MUST be in FIPS 140-2 L2+ or CC EAL 4+ HSM (EV and OV); non-exportable. | <https://cabforum.org/working-groups/code-signing/requirements/> |
| CA/Browser Forum — Baseline Requirements v3.7 PDF | RFC | CSBR §6.2.7 subscriber private-key protection; compliant cloud-HSM list (AWS CloudHSM, Azure Dedicated/Managed/Key Vault, GCP HSM, IBM, Luna). | <https://cabforum.org/uploads/Baseline-Requirements-for-the-Issuance-and-Management-of-Code-Signing.v3.7.pdf> |
| SSL.com — Which Code Signing Certificate (CSBR ballot) | Vendor-announcement | 2026-02-23: max validity reduced to 459 days; SSL.com enforced 2026-02-27. | <https://www.ssl.com/faqs/which-code-signing-certificate-do-i-need-ev-ov/> |
| DigiCert KeyLocker | Vendor-announcement | Cloud-based FIPS 140-2 L3 HSM for code signing; 1 KeyLocker = 1000 ops. | <https://docs.digicert.com/en/digicert-keylocker.html> |
| Apache Software Foundation — License v2.0 | Documentation | Apache-2.0 redistribution requirements; permissive; explicit patent grant §3. | <https://www.apache.org/licenses/LICENSE-2.0> |
| Trivy 2026-03 incident — Aqua Security incident conclusion (Discussion #10462, 2026-03-30) and advisory GHSA-69fq-xp46-6x23 (2026-03-21) | Vendor-announcement | Vendor timeline verbatim: 2026-02-27 "the attacker exploited a workflow vulnerable through a `pull_request_target` invocation in aquasecurity/trivy" (initial access and credential theft); 2026-03-01 remediation revoked the observed automation-account credentials, yet "the attacker regained persistence despite initial revocation" and "the secret rotation process was too long and complex and therefore was not effective"; 2026-03-19 the attacker "used stolen credentials to build a malicious version of Trivy v0.69.4" via the release workflow and force-pushed 75 of 76 `trivy-action` tags plus every `setup-trivy` tag at a credential stealer (dumps `Runner.Worker` memory, sweeps 50+ credential paths). Vendor hardening: every `pull_request_target` trigger removed, immutable releases, SLSA provenance, no new tokens issued until existing access was fully revoked. Fetched 2026-09-02. | <https://github.com/aquasecurity/trivy/discussions/10462>; <https://github.com/aquasecurity/trivy/security/advisories/GHSA-69fq-xp46-6x23> |

### Related ADRs and Specs

- [ADR-001](001-session-is-the-primary-domain-object.md) — first-class session primitive (every release artifact is session-recoverable through Plan-001).
- [ADR-015](015-electron-desktop-app.md) — the Electron app runs the Node its Electron pin bundles; [ADR-021](021-v1-toolchain-selection.md)'s packages' `engines.node` floor of `>=24.21.0` covers Axis 3's release CI, and the service and the CLI are native programs that need no Node.
- [ADR-018](018-windows-v1-tier-and-pty-in-the-daemon.md) — §Decision item 5 (Windows code-signing through SignPath Foundation, an ineligible project going back to the person), item 6 (SmartScreen reputation pooling under one publisher). ADR-022 axis 5 is the signing-custody overlay.
- [ADR-019](019-v1-deployment-model-and-oss-license.md) — Apache-2.0 OSS license stance (forces Axis 4's TruffleHog deferral on AGPL grounds).
- [ADR-021](021-v1-toolchain-selection.md) — Rust 1.100.0 pinned, the Cargo workspace, pnpm 10.33+, Turborepo 2.11.7, ESLint 10, Vitest 4, one Node line, 24.21+. CI job graph is named there as a success criterion; ADR-022 builds out the workflow files.
- [Spec-009](../specs/009-gitflow-pr-and-diff-attribution.md) — product-side gitflow (`GitHostingAdapter`, `BranchContextRead`, `createChangeRequest`, `PRPrepare`). ADR-022 axis 2's engineering-side `<type>/<topic>` branch shape is disjoint from Spec-009's `run/<run-id>/<topic>` via type-prefix (`feat/...` vs `run/...`).
- [Spec-023](../specs/023-self-host-secure-defaults.md) — §Behavior 7b release-manifest schema and the self-update checksum check. ADR-022 axes 3 and 5 are the implementation primitives for §7b.
- [Plan-001](../plans/001-session-core.md) — the first code built on Axis 1's CI surface and Axis 3's release surface.
