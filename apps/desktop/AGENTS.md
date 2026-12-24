# Desktop

Apply the [root instructions](../../AGENTS.md) and the relevant sections below before writing or reviewing. Paths inside the renderer start at `src/renderer/src/`. Keep that directory intact.

## Ownership

- The renderer requests work and renders results. Main owns native windows. The daemon owns service operations and durable decisions. Use the typed preload bridge and `callDaemon`. Only `services/platform/live-bridge.ts` reads `window.desktopBridge`. Validate external inputs at their boundary. Use generated types for service messages.
- Select `MainOperatingSystem` once at startup in `src/main/operating-system/`. Expose capabilities and app facts through preload. Desktop callers use that selection, including during startup. No independent `process.platform` branches in services or OS guesses from `navigator` in features or libraries. Inject the host's keyboard convention into formatting, matching, hints and conflict checks. A standalone browser supplies its own host input. A Windows window on a WSL project keeps the Windows keyboard and the project's execution target.
- Keep each fact, write, subscription and retry with one owner for its lifetime. Follow a change through the service, store, selectors and every view. Scope focus and scroll to their views. Features never import one another. Keep feature-only work local. Give shared components, hooks, stores and non-UI logic the narrowest owner serving their users.
- Inspect existing [shared operations](../../docs/operations/development/desktop/structure.md#chokepoints) before adding any formatter, persistence, cost, refresh, time, reading, daemon, markup or scroll behavior. Follow [state and view rules](../../docs/operations/development/desktop/structure.md#state-and-views) for subscriptions and rendering. Migrate all callers when creating a shared path.

## Layout

For structure changes read [boundaries and imports](../../docs/operations/development/desktop/structure.md) and the applicable [architecture sections](../../docs/architecture/desktop-structure.md). Follow [desktop terminology](../../docs/operations/development/desktop/presentation.md#naming) when choosing names or moving code.

## File and folder names

Use the [file conventions](../../docs/operations/development/typescript.md#file-and-folder-names). React components and hooks keep their symbol names. Group related modules by topic within each layer.

## Closed sets of values

Follow [TypeScript closed sets](../../docs/operations/development/typescript.md#closed-sets-of-values). Derive consumers from one definition.

## App design

Apply all [design rules](../../docs/operations/development/design.md), including the Sidekicks exception, and the [presentation and CSS rules](../../docs/operations/development/desktop/presentation.md). Check visible, accessible and spoken results together. Preserve the latest user decisions.

## Enforcement

For launch, fixtures, tests, scripts and validation read the applicable [desktop checks](../../docs/operations/development/desktop/checks.md) within the authorized phase. Before changing a lint or layering rule, check [its exact scope](../../docs/architecture/desktop-structure.md#mechanical-gates).

The numbered [mechanical gates](../../docs/operations/development/desktop/checks.md#enforcement) used by ESLint cover these topics.

1. Global bridge access
2. Refresh scheduling
3. Default exports
4. Module-level mutable state
5. Process ownership
6. Screenshot matchers
7. Stylesheet imports
8. Directory globs
9. Text snapshots
10. Renderer file order
11. Class member order
12. Window creation and isolation
13. Test and fixture restrictions
14. Deep relative imports
15. Fixture build flag
