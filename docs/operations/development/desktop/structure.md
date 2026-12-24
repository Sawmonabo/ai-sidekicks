# Desktop structure for changes

Applies to every change under `apps/desktop/`, on top of the [root `AGENTS.md`](../../../../AGENTS.md), which this file never restates. Paths are relative to `apps/desktop/` or the renderer root `src/renderer/src/`. Read [Desktop Structure](../../../architecture/desktop-structure.md) before adding a folder, moving a file, or adding or changing a lint or layering rule: it lists what each folder and feature holds and each check's exact scope. What each process does is in [Desktop Architecture](../../../architecture/desktop.md).

## Layout

The renderer root `src/renderer/src/` is never flattened into `src/renderer/`. It holds `main.tsx`, `desktop-bridge.d.ts`, the environment declarations and these folders only:

- `app/` — composition and bootstrap only; `app/hooks/` holds only the window's composition and bootstrap hooks, and a reusable hook goes to `hooks/`.
- `layout/` — persistent chrome only. `features/` — one folder per user-facing capability.
- `registries/` — the generic registration mechanisms only (`registerX`, `getX`, their types and read hooks); no `index.ts`, importers use the declaring modules.
- `services/` — external communication only, each client with its fixture implementation beside it. `store/` — app-wide projections and state only.
- `routing/` — route addresses and parsing. `components/` — shared UI, one PascalCase folder per component with its tests and CSS. `hooks/` — shared hooks. `lib/` — generic non-UI code. `styles/` — design tokens and global sheets. `assets/` — only `assets/icons/signature/`, the icon SVGs.

- **A feature** is a cohesive user-facing capability or workflow; a domain object alone never makes one, and a backend noun never makes a renderer folder. A new top-level folder needs a concrete ownership or dependency need.
- **Feature limits:** `sessions/` owns the Sessions destination whole (the list and the session screen); `settings/` holds the settings pages only; `repos/` owns git and source control; `workflows/param-form/` is used only by workflows.
- **Inside a feature** a folder is added only when needed: top views at the root, then `components/`, `hooks/`, `services/`, `contributions/`, `types.ts`, `index.ts`, and non-UI modules named for what they hold. A large feature has one sub-folder per distinct responsibility, shaped the same inside.
- **A feature's `index.ts`** is its public entry: the one module another folder imports from the feature.
- **A `services/` client is named for the contract it speaks** (`services/provider-accounts/`, an artifacts client in `services/artifacts/`), never for the feature that calls it; a call one feature alone makes stays in that feature's `services/`.
- **A hook** lives under its owner's `hooks/`. A file mixing hooks with other code is split when the other code is used without the hook.
- **Main.** `src/main/` keeps `index.ts`, `menu.ts` and `fixture-launch.ts` at its root and groups the rest into `windows/` (the one window factory and main's registry of windows), `bridge/` (main's handler for each preload bridge method), `appearance/` (the kept appearance record, the platform scheme it drives and the console theme's terminal colors main reports to the background service), `operating-system/` (what main takes from the operating system it runs on: one interface, one module per system, picked once at start), `services/` and `probes/`; a further folder is made when its first file lands.
- **Package files outside `src/`.** `build/` holds the build's own TypeScript and tests and the packaging inputs: electron-builder's after-pack hook `build/browser-snapshot.ts`, which gives the main process its own V8 snapshot; the native packaging script `build/package.ts` and the entitlements `build/entitlements.plist`; the app icon `build/icon.icon`, an Icon Composer document (the neon robot with a voice-waveform mouth), and its glow layer's source `build/icon-glow.svg`. `resources/` holds the files main loads at run time: the About panel's app icon `resources/icon.png` on Windows and Linux, a 64-pixel export of `build/icon.icon`'s default appearance; the Dock icon of a development run on macOS, `resources/dock-icon.png`, the same appearance exported at 824 pixels and centered on a 1024-pixel canvas, the margin macOS keeps around an app icon; the macOS menu-bar icon's resting face `resources/menu-bar-idleTemplate.png` and `@2x`, one-color template images drawn from `resources/menu-bar-idle.svg`, which a packaged app carries beside its archive. The renderer's logo mark paints the icon's own line layer, `build/icon.icon/Assets/tubes.svg`, as a mask.
- **Preload and shared.** `src/preload/index.ts` is the expose call alone; the exposed type is `PreloadApi` in `src/shared/`, so the preload has no `types.ts`. `src/shared/` holds desktop-only contracts as flat files; a subfolder is made when the second file of its kind lands, never ahead, and none is forbidden: the narrowest owner decides.
- **Contracts live by boundary** ([contract ownership](../changes.md#contracts) says what goes to `crates/sidekicks-contracts/js`). A front-end type lives in the renderer; a type one module uses stays beside it.

## Ownership

Every file lives with its narrowest owner, proven by its importers: a file one feature imports lives in that feature; a shared folder holds only what two or more owners import.

- **Contributions stay with their feature,** in `features/<feature>/contributions/` (one file per registry when substantial); `app/registrations.ts` calls each feature's registration and holds no table or lookup.
- **Nothing goes to `services/` because it imports the bridge, the store or `lib/`.** Domain reads, selectors, projections, identities and view models go to their owning feature, `store/` or `lib/`.
- **No feature imports another,** nor its `index.ts`. What two features share goes through `registries/` or down to `components/`, `hooks/`, `store/` or `lib/`. The session screen composes other features' panes through `app/` and the pane, contribution and registry seams.
- **A list several features read is app-wide state** (agent definitions, skills): `services/daemon/` keeps it current in `store/`, and no feature exports a list another draws. A control two features draw alike is one component in `components/`, its non-UI logic in `lib/`.
- **Attention is app-wide:** projection, count and notifier in `store/attention/`, mounted by `app/`; presentation in `layout/NotificationsList/`.
- **Every new constant lives with its narrowest owner, with its rationale.** A protocol or cross-boundary value goes to its contract or shared owner, a feature's limit to that feature, an app-wide implementation limit to the shared module that uses it.
- **An overlay goes by ownership:** one feature's wrapper lives in it; one reused by unrelated features stays in `components/`.

## Imports

- **The direction:** `shared → lib/styles/assets → routing → components/hooks → store → services → registries → features → layout → app`. Each folder imports only folders before it; `services/` may import the store's types.
- **Package imports** (`#renderer/*`, `#main/*`, `#preload/*`, `#shared/*`, `#fixtures/*`, `#test/*`, `#build/*`) are defined once, in `package.json` `"imports"`, which Node, TypeScript, Vite, Vitest, knip and dependency-cruiser all read. An import across top-level folders uses one; one inside a feature or module stays `./`. No file in the package imports through three or more `../` (gate 14 checks the renderer). Files outside `src/` may use them too. A file only a bundler loads (`vitest.config.ts`, `electron.vite.config.ts` and the modules they import) may name the real file with its extension (`#renderer/styles/glyphs.ts`). A file Node loads directly (electron-builder's after-pack hook `build/browser-snapshot.ts`, a script run with `node`, and every module each of them imports) must name the real `.ts` file (`#shared/failure-message.ts`), since Node maps no `.js` specifier to a `.ts` source.
- **The process boundary.** The renderer requests, main owns the native windows, the daemon owns the work. The daemon client runs in its own `utilityProcess` (its entry in `src/main/services/daemon/client/`): it loads the Rust client's Node-API package, whose addon checks each request's params before it leaves, owns the method allowlist, and reaches the page over a `MessagePort`; main's `bridge/daemon.ts` keeps only the file-token answers. The renderer holds no Electron, Node or filesystem authority; it reaches the `window.*` and `preview.*` contracts only through its `services/` clients, and gets `PlatformBridge`, which every host implements, from `PlatformBridgeProvider` (`usePlatformBridge`).
- **Renderer import bans.** Renderer code never imports `main/` or `preload/`, relatively or through `#main` / `#preload`, nor Electron or a Node builtin. `src/shared/**` may import the contracts package and nothing else (`shared-imports-nothing`): no Electron, Node builtin or React. Main and preload never import renderer code; a value both sides need lives in `src/shared/`.
- **The service's messages are read as their generated types,** never checked: the window and main take each reply, frame and event as the type `@ai-sidekicks/contracts` generates for it, since both come from one source. A value that crosses in from elsewhere (a stored workflow artifact's items, an id an address names) is checked in `services/` with its generated Ajv check; elsewhere, renderer code imports no contracts check, and a test may run one to build or check contract-shaped data. The renderer takes no `zod`; main's own IPC and file schemas stay Zod.

## Chokepoints

- **Figures:** only `lib/wire/figures.ts` formats a wire value: strings verbatim in mono, quantities through `Intl`, bytes scaled by 1024, and a time's hover title on the machine's own clock with its zone (`formatZonedDateTime`). `lib/intl-formatter-cache.ts` holds the `Intl` instances and their cap.
- **Persistence:** every durable write goes through `store/persistence/` and its closed value-class enumeration; one byte-measurement function serves every cap. Drafts never reach it.
- **Cost:** every cost figure comes from the committed-spend read; the renderer sums nothing.
- **Refresh:** every refresh goes through `lib/reads/refresh/scheduler.ts`.
- **Time:** renderer code never calls `Date.parse` or `new Date(<string>)` and never orders time stamps as text.
- **Readings:** a reading is one class that publishes what a surface reads _and_ holds the daemon connection, the refresh scheduler and the `ReadTriggerTarget` members `triggeringEventKinds` and `requestRead`, so it can always be asked again. A class publishing only what an act settled holds none of them and is not a reading.
- **Daemon calls:** a surface reaches the daemon through `callDaemon` (`services/daemon/reply.ts`), which takes the reply as the method's generated type and answers `served` or `refused`. A suite answering one method spreads a real bridge through `withDaemonCall` / `withDaemonSubscribe` in `tests/helpers/fixture/bridge.ts`, never its own.
- **Markup:** `components/Markdown/MathBlock.tsx` is the one `dangerouslySetInnerHTML` site (KaTeX's interface is a markup string); a second is rejected.
- **Scroll:** only `lib/scroll/chokepoint.ts` writes a scroll offset, and every write names its caller. No `scrollTop` write elsewhere and no `scrollIntoView`: glide through the chokepoint.

## State and views

- Stateful logic is an encapsulated class with private fields. A module-level `let`, `Map` or `Set` singleton and an exported collection are rejected in every desktop file; [gate 4](checks.md#enforcement) lints the `let` in shipped renderer source, and review catches it everywhere else.
- React components are function components that render. Effects, subscriptions, derivations and store construction live in a class or a hook, never a render body.
- **One store never holds another store's flag.** The window store (one per window) and the session store (one per open session) never import each other and share no member name; the registry, hooks and schedulers above them compose the two.
