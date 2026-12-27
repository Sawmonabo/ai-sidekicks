# Contributing

How work lands (branches, squash-merge, what CI and review mean on `develop`, the rules): [AGENTS.md](AGENTS.md). This file holds the mechanics.

## Setup

Install rustup, which installs the toolchain `rust-toolchain.toml` pins, and a C compiler for the crates `cc` builds (the bundled SQLite and the daemon's SQLite shell among them): Xcode's Command Line Tools on macOS, `gcc` on Linux, and [the Windows setup](#windows-development) on Windows. Then run `pnpm install`.

## Windows development

The built desktop needs no compiler. For development, choose the checkout you work in and run these commands from its root.

| Checkout | First setup |
| --- | --- |
| Windows x64 with Git and WinGet | From a Git checkout run `powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\tools\windows\bootstrap.ps1`. Open a new terminal after WinGet installs tools. If Node, pnpm, rustup and [mbx](docs/operations/rust-build-cache-runbook.md) are already set up, use `pnpm windows:setup` directly. |
| Ubuntu x64 under WSL | Keep the checkout on the Linux filesystem. Run `pnpm windows:setup` with the Linux prerequisites, Node, pnpm, rustup, [mbx](docs/operations/rust-build-cache-runbook.md), `uv`, `curl`, `unzip` and a current apt package index. |

For either checkout, `pnpm windows:build` checks the tools again and installs workspace dependencies from the frozen lockfile on a fresh checkout. It builds the local desktop, service and CLI without running the standalone web, `@ai-sidekicks/channel` or control plane builds. Run `pnpm install --frozen-lockfile` after dependency changes.

Setup reuses the `wasm-bindgen` release in `Cargo.lock` or stages the [upstream binary](https://github.com/wasm-bindgen/wasm-bindgen/releases) in the checkout after verifying its SHA-256 digest. When bumping `wasm-bindgen`, update both host digests in `tools/windows.mjs` alongside the release hashes in `.github/workflows/ci.yml`.

- **Native Windows** uses the MSVC Rust host. The [PowerShell bootstrap](tools/windows/bootstrap.ps1) offers missing Node LTS, the repository's pnpm version and rustup through WinGet. It uses an existing mbx or verifies and installs the [Windows download](https://github.com/jdx/mr-boxington/releases) under `%LOCALAPPDATA%\mbx`, then runs `mbx setup` for Cargo and rust-analyzer. The Windows commands use the shim automatically. Setup checks for [Visual Studio C++ tools](https://learn.microsoft.com/en-us/cpp/overview/acquire-msvc) and offers missing components from the [development configuration](tools/windows/development.vsconfig) through Visual Studio Installer or WinGet. It also offers NASM for x64 assembly. Review installer prompts and reopen PowerShell if asked.
- **WSL** installs the pinned toolchain's Windows target through rustup. Setup uses existing LLVM tools when available and extracts missing tools locally. [cargo-xwin](https://github.com/rust-cross/cargo-xwin) supplies the SDK, C++ runtime libraries and compiler flags for the same MSVC target as the desktop addon. This keeps the Windows dependencies out of the Linux build and requires no changes to the Windows host. Review [Microsoft's terms](https://go.microsoft.com/fwlink/?LinkId=2086102) at first setup. To accept them without a terminal prompt pass `--accept-microsoft-license`.

Checkout-local tools and the WSL development output live in the ignored `.cache/windows` directory. The SDK and C++ libraries use [cargo-xwin's cache](https://github.com/rust-cross/cargo-xwin#environment-variables), normally `~/.cache/cargo-xwin/xwin` on Linux. It follows `XDG_CACHE_HOME` and honors `XWIN_CACHE_DIR` if set. Keep the cache path free of spaces. Other checkouts can share the SDK, so leave it in place when cleaning this checkout. Use the [mbx cleanup steps](docs/operations/rust-build-cache-runbook.md#reclaiming-disk) for compiled artifacts.

### Running the Windows development build

After `pnpm windows:build`, use PowerShell. For a WSL checkout, first copy the complete `.cache/windows/desktop` folder to a local Windows drive. It includes the Windows desktop, both native modules, the service and CLI, PDFium, notices and a matching Linux guest runtime. The original checkout still runs the Linux desktop.

| Run from | Start the Windows app | Optional desktop shortcut |
| --- | --- | --- |
| Native checkout root | `.\.cache\windows\desktop\electron\electron.exe .\apps\desktop` | `powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\tools\windows\shortcut.ps1` |
| Windows copy of the WSL build | `.\electron\electron.exe .\apps\desktop` | `powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\shortcut.ps1` |

The shortcut opens this build with its app folder argument. To open the Linux desktop through WSLg instead, append `-Distro Ubuntu -Checkout /home/me/dev/ai-sidekicks` to the shortcut command, substituting the distribution and Linux checkout path. The shortcut uses the copy's `electron\icon.ico`. Keep the copy in place or supply `-Icon` with a permanent local path to that file. A shortcut pointing elsewhere is left untouched.

For the native Windows app, electron-builder writes the AI Sidekicks name and icon into the development copy for Task Manager's **Processes** tab. **Details** still lists `electron.exe`. [Electron uses that filename](https://github.com/electron/electron/blob/v44.7.0/shell/browser/api/electron_api_app.cc) to distinguish development from an installed app, which has its own profile and service. WSLg runs the app as a Linux process.

For hot reload on a Windows checkout, set `$env:ELECTRON_EXEC_PATH = (Resolve-Path .\.cache\windows\desktop\electron\electron.exe).Path` in PowerShell before running `pnpm --filter @ai-sidekicks/desktop dev`.

### Linux and macOS development launchers

Run `pnpm build` first. These launchers reopen the built app from the same checkout and use its development profile.

- **Linux** — Run `pnpm --filter @ai-sidekicks/desktop linux:electron`. Install the printed file with `desktop-file-install --dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications" <file>`. For a packaged Linux directory, pass the absolute path to its `ai-sidekicks` executable after `linux:electron`. That entry opens the installed profile.
- **macOS** — Run `pnpm --filter @ai-sidekicks/desktop mac:electron`, then `open '.cache/mac/AI Sidekicks.app'`. This local bundle uses an ad hoc signature. Regenerate it after upgrading Electron.

## Local service files

On Linux and Windows, `pnpm build` stages PDFium and its notices beside the development daemon. For a direct Rust build, run `mbx build --locked -p sidekicks-daemon -p sidekicks-cli`, then `pnpm runtime`. Use `--folder` for a profile other than `target/debug` and `--pdfium` for an offline copy of the pinned archive. Both sources use the same SHA-256 check.

For a Windows checkout that opens WSL projects, run `pnpm runtime --wsl-output <windows-bin>` on Linux for each C library. The destination is the folder containing `sidekicks-daemon.exe`. The command uses `readelf` to check the programs before packing the archive and its digest. Cross builds take `--target` with `linux-x64`, `linux-arm64`, `linux-musl-x64`, `linux-musl-arm64`, `win-x64` or `win-arm64`. On musl, build the CLI statically and the daemon with `-C target-feature=-crt-static` and `-C link-arg=-Wl,-rpath,$ORIGIN` (keep the dollar sign literal). Supply the target's `libgcc_s.so.1` with `--libgcc` when cross-compiling.

## Desktop tests

On Linux or WSL, install `xvfb`, `xauth`, `openbox`, and `util-linux` to run the Electron tiers in the background. From the repository root, `pnpm turbo run test:e2e --filter=@ai-sidekicks/desktop` builds the fixtures and runs the tests. With the fixtures already built, `pnpm --dir apps/desktop exec vitest run --project=e2e` uses the same private display. Smoke, including the GC probe, bundle, and endurance also use a private display.

On macOS and Windows, `pnpm test` runs the desktop main-unit, renderer, and headless browser tiers. The Electron tiers run in Linux CI on a private display. Foreground macOS cases run in the dedicated GitHub-hosted job.

## Commits

Conventional Commits: `type(scope): subject`. Types: `feat fix build chore ci docs perf refactor revert test`. The subject starts lowercase and the header is at most 72 characters. Scopes are package and crate nouns (`contracts`, `client-sdk`, `search`, `search-ranking`, `compression`, `daemon`, `control-plane`, `desktop`, `cli`, `terminal`, `platforms`, `std`, `store`, `ipc`, `workspace`, `policy`, `workflow`, `provider`, `mcp`, `shell`, `agent`, `session`, `approval`, `queue`, `artifact`, `browser`, `recovery`) or `repo`, `architecture`, `docs`, `crates` (a change across several of the Rust crates), `deps`, `ci`, `format`, `release`; the hook warns on anything else and does not block. Footers: `Refs: Plan-NNN` when the change belongs to a plan; `Co-Authored-By:` for AI-authored commits.

## Branch names

Cut every branch from `develop` as `<type>/<topic>` in kebab-case, where `type` is one of `feat`, `fix`, `refactor`, `chore`, `docs`, `test`, `ci`.

## Hooks

`pnpm install` installs Lefthook. A linked worktree without its own dependencies can use the main checkout’s installation when both `pnpm-lock.yaml` files match byte for byte. Otherwise install dependencies in that worktree. The [worktree lock](tools/lefthook-worktree-lock.mjs) serializes pre-commit across checkouts while Lefthook hides and restores unstaged hunks.

Format the files you own before self-review. Give each command explicit paths. For a file shared with another change, format the intended version separately with the same repository configuration and review the resulting diff.

- Rust under `crates/` uses `rustfmt --config skip_children=true` to leave neighboring modules alone.
- JavaScript, TypeScript, data, styles and documentation use `pnpm exec prettier --write --`.
- TOML uses `pnpm exec tombi format --`.

Stage only the self-reviewed selection. Follow the [review schedule](docs/operations/development/review.md#independent-review) for independent checks. [Pre-commit](lefthook.yml) checks formatting and ESLint in parallel with the staged Gitleaks scan. Commitlint checks the message. A failure leaves corrections to the writer. Review the corrections before staging them. Never bypass hooks. Install [Gitleaks](https://github.com/gitleaks/gitleaks) for local scanning. Its absence produces a local warning. GitHub scans pushes and pull requests to `main` only.

The worktree hook needs `jq` and `python3`. `lychee` is optional locally and CI installs its own. Claude Code's TypeScript code intelligence runs the workspace's own TypeScript 7 server after `pnpm install`. Rust code intelligence needs the `rust-analyzer` rustup component.

## Pull requests

Open the PR with the whole description in the first `gh pr create` call. Pull requests targeting `main` have two summary checks, `ci-gate` and `docs-corpus-gate`. GitHub CI skips pull requests targeting `develop`. The squash subject becomes permanent history, so keep it commitlint-valid including the ` (#NNN)` suffix. Merge with `gh pr merge <n> --squash --delete-branch`; auto-merge is off, so `--auto` errors. Retarget stacked pull requests to `develop` before deleting their base, or GitHub closes them for good. After a merge, remove the finished worktree and fast-forward local `develop`.

## Two kinds of work

- **Plan work** builds a phase of a `docs/plans/NNN-*.md` plan. Put `Plan-NNN Phase N` in the PR title so `git log --grep` finds it later. Write or amend the plan when it helps you think; land it with the code or not at all.
- **Everything else** (fixes, tooling, dependencies, docs) needs no plan relationship.

## Worktrees

`git worktree add .worktrees/<name> -b <branch> develop`. Run `pnpm install` inside a fresh worktree. Never remove a worktree another session is using (see [worktree safeguards](docs/operations/development/review.md#repository-safeguards)). Never `git stash` while more than one worktree is live; `refs/stash` is shared.
