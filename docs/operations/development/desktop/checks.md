# Desktop setup and checks

Use only permitted targets during [combined validation](../review.md#validation). Launch, packaging, CI and display instructions describe their respective environments. Read runner setup and subprocesses before selecting cases. Skip aggregates that would execute restricted cases. Follow the [regression rule](../review.md#regression-tests) for any new test.

## Launching

`pnpm --filter @ai-sidekicks/desktop dev` runs the app on the renderer's dev server. After `--`, `--fixture <scenario>` plays a scenario from `fixtures/index.ts` and `--session <session-id>` opens one of its sessions; `src/main/fixture-launch.ts` checks both against the catalog. An unknown scenario, a missing value or a session the scenario lacks stops the launch before any window opens, with no fallback. Only the development build and `build:fixtures` carry scenarios; every other build refuses `--fixture`.

`pnpm --filter @ai-sidekicks/desktop package` builds the native app into `dist/` after the workspace packages are built with `pnpm build`. `build/package.ts` builds `sidekicks-daemon` and `sidekicks` in the release profile into `out/service/bin/`, which the app carries in its resources, and runs electron-builder with `appId` set from the contracts' `APP_BUNDLE_IDENTIFIER`. Windows produces an NSIS installer with a Start menu shortcut under that identifier. Linux keeps the executable and the service together in the unpacked directory. On macOS the script builds `AI Sidekicks.app`, signed with the identity `CSC_NAME` names, and refuses to run without one. electron-builder signs every Mach-O on its own with the hardened runtime and `build/entitlements.plist` (only `allow-jit`), and logs the identity's name. The daemon admits the packaged app's client helper by its signature only when the daemon itself carries the app's team. On macOS electron-builder compiles `build/icon.icon` with `actool`, which only Xcode 26 or later has, so `xcode-select` must point at that Xcode and its license must be accepted. The package carries the hardened fuse wire, which `build/release-artifact-fuses.test.ts` reads from it.

## Validation commands

For the authorized desktop validation run `test:changed <base-ref>` plus the files you authored, and `structure`, both under `pnpm --filter @ai-sidekicks/desktop run`. For a PR, also run the applicable [root checks](../review.md#validation) and `pnpm -w exec eslint .`; every one clean. `test:changed` exits `2` with no ref or a file no project claims. `test:renderer` is the cheap headless tier. The aggregate `test` runs the headless tiers on macOS and Windows and adds Electron on Linux.

## Fixtures

Fixtures conform to production boundaries and never define them.

- `fixtures/` holds scenario definitions and scripted data only, and never ships: a release build carries no fixture code and no catalog.
- A fixture implementation sits beside the real owner it substitutes, as a `*.fixture.ts` module. Code that ships never sits in any `fixtures/` folder, even when it is a default a fixture can replace. `app/fixture/composition.ts` chooses fixture implementations once, at startup; no `if (fixture)` anywhere else.
- No `demo/`, fake backend layer or generic fixture method catalog. Fixture-only types stay in `apps/desktop`. Code says `fixture` and `scenario`, never `demo`; a scenario is named for the stable behavior it exercises, never an incidental count or sample content.
- `fixtures/` imports `src/` only as types. Only fixture implementations, `app/fixture/composition.ts`, `app/pane-harness/`, `tests/` and `src/main/fixture-launch.ts` import `fixtures/`.

## Tests

- A test sits beside its subject as `*.test.ts(x)`, across `src/**`, `build/**` and `scripts/**`. Playwright runs inside Vitest as the Electron driver.
- `tests/` holds only tests spanning modules or the app: `helpers/` and the tiers `browser/`, `e2e/`, `endurance/`, `accessibility/`, `budget/`, one Vitest project each, globs disjoint. A test reading one scenario's data sits beside that scenario.
- Shared scaffolding lives once per role in `tests/helpers/`; a module one tier alone uses sits in that tier's folder; a tier hand-rolling a role another has is rejected. Node helper tests sit beside their helpers in `main-unit`.
- A test never reimplements the rule it checks or drives a stand-in for the module under test. Every clean result has a negative control that fails.
- The smoke, bundle, end-to-end and endurance projects own their test display through `vitest/electron-display.ts`. On Linux, including WSL, install Xvfb, `xauth` and `setpriv` from util-linux. End-to-end and endurance also need Openbox. The project owns an authenticated X server on an abstract Unix socket with TCP disabled, discards inherited display settings and closes the display at teardown. The kernel ends the display processes if the coordinator dies.
- The dedicated GitHub-hosted macOS window job is the native Electron entry point. The renderer, browser and main-unit projects run without an Electron desktop on macOS and Windows.
- A test launching Electron goes through `tests/helpers/electron/harness.ts`, `tests/helpers/smoke-probe/harness.ts` or `tests/lifecycle.gc.test-support.ts`. All pass the project display to the child and request unobtrusive windows unless the hosted macOS job grants a foreground window. No `show()`, `showInactive()` or `focus()` outside `src/main/windows/reveal.ts`.
- A spawned child's lifetime belongs to the test (gate 5's module kills it on `onTestFinished`), and a spawner's deadline fires before its per-test budget.

## Executables and config

- Every file under `scripts/**` and `build/**` is TypeScript, run with `node --experimental-strip-types`, typechecked by `tsconfig.scripts.json` or `tsconfig.build.json`. No `.js`, `.mjs` or `.cjs` executable, no hand-written `.d.mts`. A file neither `pnpm build` runs nor a package script names belongs in `src/`.
- Budgets and their unit factors live in `tests/budget/document.json`; a test never restates a threshold.
- A new Vitest project lands with all five of `vitest.config.ts`, a `test:<project>` script, a Turbo task with `inputs`, a line in the aggregate `test` script, and a matrix entry in the `desktop` job of `.github/workflows/ci.yml` (`desktop-slow` for a nightly and `main`-only tier); a deliberate omission records its reason beside the registration. `exclude` spreads Vitest's default in.
- Tiers sharing `out/**` (`build`, `build:smoke`, `build:fixtures`) sit in separate matrix legs.
- A new `tsconfig*.json` reaches `typecheck` in the same commit; no two configs share an `outDir`; a `tsconfig` nothing reaches is deleted.
- A budget marked `enforced` is reachable from the aggregate `test` script and a CI job, its `measuredBy` naming a harness holding its subject; otherwise it is `n/a` naming the wiring task. Every renderer PR runs every tier whose subject is in-tree and reports an absent one `n/a`, except the accessibility and endurance tiers, which run only by name until the console-polish unit makes them gates on every PR.
- Every bounded wait in a launching tier's body draws on the tier's allowance through `boundedMs`; a wait with its own literal is rejected.

## Enforcement

`structure` runs `structure:dead-code` (the root `knip.json`) and `structure:layering` (`.dependency-cruiser.mjs`: cycles, orphans, the [import direction and boundaries](structure.md#imports), folders outside [Layout](structure.md#layout)); CI runs them as two Turbo tasks with `--continue`. `lint` (`eslint.config.mjs`) carries the import bans and the gates below. A kept file nothing imports and that imports nothing takes, beside its `ignoreFiles` entry, its exact anchored path in `no-orphans`' `pathNot` with the same comment, never a directory or a pattern; both leave together.

The mechanical gates; each one's file set and lifts are in [Desktop Structure §Mechanical Gates](../../../architecture/desktop-structure.md#mechanical-gates).

1. `window.desktopBridge` is read off the global only in `services/platform/live-bridge.ts`: `readInstalledBridge` there feeds `PlatformBridgeProvider`, and `readFixtureLaunch` there, called only by `app/fixture/composition.ts`, reads the fixture launch. An alias that dodges the selector is rejected in review.
2. No `setInterval` in renderer source.
3. No `export default` outside the package-root tool configs.
4. No module-level `let` in shipped renderer source.
5. Within test workers, `tests/helpers/electron/child/spawner.ts` owns `spawn` and registers the kill on `onTestFinished`. The Vitest coordinator's `vitest/electron-display.ts` owns the display processes for the whole project. In the app, `src/main/operating-system/detached.ts` launches the service and the chosen editor so each can outlive the app.
6. No `toMatchScreenshot` matcher.
7. A `.css` import follows [Styling](presentation.md#styling).
8. No directory `import.meta.glob` under `src/`.
9. No text-snapshot matcher: it records whatever the code produced on its first run and passes. Assert the value.
10. Renderer file sections: exported types and interfaces, the exported class, the exported function, then everything private. A private type that exactly one helper uses may sit directly above that helper. The constants a file already has stay where they are.
11. Class order: fields, constructor, public methods, then everything else.
12. Windows are built only in `src/main/windows/factory.ts`. `contextIsolation`, `sandbox` and `webSecurity` are written only as the literal `true`, `nodeIntegration` and `nodeIntegrationInWorker` only as the literal `false`.
13. `tests/` and `fixtures/` carry the renderer's time bans (see [Chokepoints](structure.md#chokepoints)) and its exported-collection ban, and the test bans: no `enum`, no `export *`, no `export default`, no screenshot matcher (gate 6), no text-snapshot matcher (gate 9), and no dynamic `child_process` reach (gate 5).
14. No deep relative import (three or more `../`) in renderer source.
15. Only `app/App.tsx` reads `__FIXTURE_BUILD__` in renderer source.

A new gate states its file set and lifts in [Desktop Structure](../../../architecture/desktop-structure.md), never left to be found in the config. Structure enforcement admits two ESLint plugins: `eslint-plugin-perfectionist` (gates 10 and 11 only) and `eslint-plugin-check-file`.
