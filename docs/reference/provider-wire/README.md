# Provider Wire Reference

Measured reference for the wire surfaces of the provider CLIs the local runtime daemon drives, one file per provider: the Codex `app-server` JSON-RPC protocol (`codex-driver`), with its conversation cut in a file of its own, and the Claude Code headless CLI (`claude-driver`). Each provider file records the CLI version its shapes were measured at and labels every claim on two independent axes — how much we **trust** the shape is correct and current (the TRUST axis), and **where the claim came from** (the orthogonal PROVENANCE axis).

The Codex driver builds its Rust bindings from the complete, compressed experimental export checked into the repository. Its build script verifies the SHA3-256 digest before reading the schema. An ordinary build needs neither an installed Codex CLI nor a network request for its protocol. The installed CLI remains the source of runtime capabilities.

## Files

| File                     | Provider                       | Measured at         | Anchor                                                         |
| ------------------------ | ------------------------------ | ------------------- | -------------------------------------------------------------- |
| [`codex.md`](codex.md) | Codex CLI (`codex app-server`) | `rust-v0.180.0` bundle, `codex-cli 0.162.1` binary census | [Tagged export](https://github.com/openai/codex/tree/rust-v0.180.0/codex-rs/app-server-protocol/schema/precomputed) and separately identified probes |
| [`codex-conversation-cut.md`](codex-conversation-cut.md) | Codex CLI, the undo's conversation cut | `codex-cli 0.162.1` | as `codex.md` |
| [`claude.md`](claude.md) | Claude Code headless CLI       | `2.1.300`           | a string census of the measured binary + the official docs census |

The baseline identifies the declarations used in development. An installed version number alone never disqualifies a session. Check actual behavior on the connection that serves each feature. See [Versions](#versions).

## The two axes: TRUST and PROVENANCE

Every wire claim in these files carries two labels. They answer different questions and **must not be collapsed into one scale** — that conflation is the mistake this vocabulary exists to prevent (see [Why the axes stay orthogonal](#why-the-axes-stay-orthogonal) below).

### TRUST — how sure are we the shape is correct and current at the measured version?

Four grades, most to least confident:

| Grade | Meaning |
| --- | --- |
| **Verified** | Reproduced against the measured binary this authoring pass — regenerated schema, string-census of the measured binary, or an observed runtime probe. |
| **Documented** | Stated in the vendor's official reference or changelog for the measured version, but not independently reproduced here. |
| **Derived** | Deduced from adjacent evidence (a sibling type, an enum member, a related method) rather than stated or reproduced directly. |
| **Provisional** | Asserted but unconfirmed at the measured version, or upstream-gated / under active development / explicitly hedged. Preserve the source's modal hedge — never upgrade a "may/should" to a "must/always". |

### PROVENANCE — where did the claim come from?

An orthogonal axis recording the source of each claim, most to least authoritative. Its top grade is **Generated schema** — the vendor's own binary emitting its exact protocol:

| Grade | Source |
| --- | --- |
| **Generated schema** | The provider binary's own schema/binding generator (Codex `app-server generate-json-schema` / `generate-ts`). **Canonical over prose docs**: when a generated shape and a prose doc disagree, the generated shape wins. |
| **Upstream source** | The vendor's own published source, read at a **release tag** (e.g. `openai/codex` `rust-v0.162.1`). Records what the generator cannot: runtime gating, attribute markers, and dispatcher behavior that never reaches a generated type. Cite the tag, never a branch — `main` is not a version. |
| **Official docs** | The vendor's published reference or changelog, cited by version anchor. |
| **Binary probe** | `--version` / `--help` output, an exit-code probe of an argument, a string census of the measured binary, or observed wire traffic. |
| **Cross-reference** | Deduction from adjacent in-repo evidence (a spec, an ADR, another in-repo reference). |

**Why tagged upstream source is a _provenance_ value and not a _trust_ grade.** A trust grade answers "how sure are we", and as one it would fold a source into a confidence scale — the exact conflation [Why the axes stay orthogonal](#why-the-axes-stay-orthogonal) rejects. A provenance value answers "where did it come from", and tagged upstream source is a genuinely distinct origin from the other four: it is not generator output, not a vendor prose page, not in-repo, and not something a probe of the installed binary can reach. Be precise about that last clause, because it is narrower than it first looks. A probe **can** establish that a gate exists — running Codex's default and `--experimental` generations against each other shows the notification unions identical while the request unions differ by 63 (at `0.160.0`), which is only explicable if something outside the schema does the filtering. What a probe cannot reach is the **rule**: which entries are marked, what the dispatcher does with the marker, and under what connection state. That is `transport.rs`, and recording it as **Binary probe** or **Cross-reference** would misstate where it came from and make it unre-verifiable. It is a PROVENANCE value only and changes no TRUST grade.

### Why the axes stay orthogonal

A **fifth TRUST grade, "schema-generated"**, ranked above Verified, is **rejected**. Schema generation is a _source_, not a _confidence level_: a generated shape is **Verified**-trust because it was reproduced at the measured version, and its origin is recorded independently as **Generated schema** provenance. Folding the two loses the cases where they move apart:

- **Same provenance, lower trust.** Codex's eleven `thread/realtime/*` **server notifications** are **Generated schema** provenance and **Verified** present in the default-generated `ServerNotification` union at `0.162.1` — and their trust is nonetheless **Provisional**, because the tagged upstream source shows every one of them carries an `#[experimental]` marker and is silently dropped for a connection that did not opt in (see [`codex.md`](codex.md#threadrealtime--realtime-voice-gated)). Provenance unchanged and top-of-axis; trust floored anyway. A single "schema-generated" grade could not express this — it would have read as maximum confidence in a surface a default connection never receives.
- **High provenance, only Documented trust.** Claude Code's `system/init` `capabilities` token list is **Verified** at `2.1.300` from a **Binary probe** (the string census reproduces the field's own description verbatim), but the vendor's statement about _which release_ each token first appears in is **Official docs** provenance and only **Documented** trust — the measured binary can show a token exists today, and cannot show when it arrived. Higher provenance, lower trust, on the same field.

So the rule is: **record trust and provenance separately; never derive one from the other.** Schema generation sits at the *top of the PROVENANCE axis*, never on the trust scale.

## Versions

- **Record the build and evidence separately.** Name the release, launch mode and relevant account or model conditions for each observation. A tagged declaration establishes a shape. Runtime behavior needs separate evidence.
- **Read the running build from its own response.** Use Claude’s `get_binary_version.version` or the Codex token immediately after the echoed client name and slash in `initialize.userAgent`. Ignore the caller’s version and other reply text. A successful response can leave the build unidentified. It cannot establish a build match or replace a live protection check.
- **Keep compatibility local to the feature.** Prefer provider reports and decisive non-mutating checks that spend no turn. Otherwise use the actual result. Keep drafts, history and unrelated capabilities available. Startup, restore, switching and routine checks stay quiet. Explain a confirmed restriction at the attempted action and clear the explanation when resolved. Preserve protections and surface actual blocking failures, including sandbox failures. Never publish a blanket feature-loss notice to the transcript or notification surfaces.
- **Keep the choice of Reviewed.** Check the actual account, model and place before using it. While support is unknown or unavailable, use Ask, or Read-only when policy restricts Ask too. Show the effective level in the control. Retry quietly. Restore Reviewed when supported unless the person made another choice, including a deliberate choice of Ask.
- **A fact holds at the version it names.** Both CLIs ship often — Codex a minor every 1–2 weeks plus near-daily alphas; Claude a stream of point releases (four builds, `2.1.295` to `2.1.300`, landed on the authoring machine in the week before `2.1.300` was measured). A consumer reads each claim as true at its measured version, not as a statement about whatever build is installed today.
- **Refresh before release.** Compare the latest stable interfaces for each provider against the existing baseline. Check affected behavior on supported launch paths. For Codex, replace the complete tagged experimental export and its digest together. Reconcile generated and hand-written callers, notifications and approvals. Bundle inclusion alone grants no capability or experimental opt-in. For Claude Code, compare measured behavior, documentation and SDK declarations.
- **State the counting basis with any census number.** Unless explicitly labeled otherwise, method and notification counts use the **default (non-experimental) generation**, one entry per arm of the generated union root, keyed on that arm's `method` constant. `--experimental` generation yields larger numbers on the **request** roots but an identical set on `ServerNotification` (measured at `0.141.0`, `0.149.1`, `0.150.1`, `0.159.2` and `0.160.0`), so the two bases diverge per-root rather than uniformly and a differently-basised count is not comparable to these. A new census counts on this same basis or says which basis it used instead, and **measures both endpoints with one script in one run** — never one endpoint now and the other from memory, and never two endpoints counted by two different methods.

A census is a comparison, so the counting method, not just the count, has to be held fixed across the endpoints being compared. A source-declaration count and a generated-schema count are not the same number: at `0.160.0` the tagged upstream source declares **85** `ServerNotification` variants where the binary generates **83** (the two declared-but-ungenerated variants are named in [`codex.md`](codex.md)), and the same two-arm gap held at `0.150.1` (81 against 79). Each measurement is internally consistent on its own basis, so a mixed pair is caught only by re-measuring both endpoints with one script that counts top-level union arms.

## How consuming docs cite these files

- A spec or plan describing provider wire behavior adds a `Reference:` line linking the relevant provider file, rather than restating the shape inline. The link target is these files; keep the cite section-level (the measured version is stated in the file header) so it survives regeneration.
- **Driver fixture paths are cited as plain text, not links**: each provider file names the folder holding the captured-wire fixtures its driver tests its normalizer against.
- **Do not restate a provider version as a requirement in a spec or plan.** A spec or plan cites the file, and the measured version lives in one place. A **version-anchored evidence** claim is the exception: "measured at `X`" records what a probe saw at that build and stays true whatever build is installed later.
