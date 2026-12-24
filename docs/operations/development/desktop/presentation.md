# Desktop presentation

Apply the [design rules](../design.md) to all visible changes. Follow these implementation rules in addition. Review the rendered behavior, wording and announcements together.

## App design

- Use the two attention hues in the design rules. Every attention color comes from an `ATTENTION_ROLES` role in `src/shared/theme/palette.ts`. Each theme supplies its values. The brand accent is one desaturated cyan for interactive affordances and a running state. Never use raw hex, named colors or `oklch()` for attention treatments in stylesheets. Black with alpha in a `box-shadow` is opacity.
- Write sentence case. A receipt states what happened. Avoid exclamations, congratulations and title case.
- **A line is said only when what it reports changed after its view's first read settled.** The person's act, a state change pushed after the first read, the view's own first read failing (assertive) and the delayed loading line speak through the window's one announcer; what the first read or a replay draws, what a remounted row redraws and words drawn again as they last stood are plain text reached by browsing. A line, or a view's summary of its read, speaks through `AnnouncedLine` or `useAnnounceWhenChanged`, never a live role of its own, and a view marks what it opens with in `StandingContent`.

## Naming

- **Renames.** Beyond when the general rename rule allows ([Names](../conventions.md#names)), an identifier, file, CSS class or token here also changes when it is unclear or its responsibility or owner changes.
- **Screens.** A destination's view is a screen (`Screen<Id, Params>`, `SessionScreen`, `AgentsScreen`), and "screen" names nothing else. `ScreenView` is only the frame region showing the screen the rail picked. Routing stays in `app/AppRouter.tsx`. A session's arrangement of panes is its pane layout, never "screen view" or "deck".
- **A product screen or page keeps one name end to end:** folder, component, route or destination id, address, navigation label and page heading.
- **"Workspace"** means only the managed folder on disk a session is bound to; there is no `features/workspace/`.
- **`transcript` and `preview`** name the transcript and the Preview pane; a name about the real browser the pane drives keeps "browser".
- **Keybindings** are `Keybinding`, `keybinding`, `keybindings` in identifiers.
- **`shared`** means code both Electron processes use.
- **Electron's main process is `main`;** persistent interface chrome is `layout` or `AppShell`.

## Styling

Plain CSS on global design tokens in `styles/`. No `*.module.css`. The one Sass file, `components/Markdown/typesetter/sheet.scss`, builds KaTeX's sheet from its own source with only the `woff2` faces Chromium loads; nothing else is written in Sass.

- A sheet one component owns is named for it and imported by it, beside it (`ChordHint.tsx` imports `./ChordHint.css`); a sheet renamed for a component moves its import to that component.
- Class families different components own split at that seam. One cohesive concern several components of a feature share stays one sheet, imported by the feature's top view or its lazily-loaded chunk root; a sheet is never split only because several components take part in one concern.
- A global sheet (a utility class, or a treatment shared components compose) lives in `styles/`, imported by `main.tsx`.
- No file imports another folder's sheet, except a chunk root and `main.tsx`.
- A CSS class has one owning stylesheet; two sheets declaring it at equal specificity resolve by load order.
- A treatment several features share is one class in a `styles/` sheet, applied beside the control's own class (the action button and disclosure trigger in `styles/action-buttons.css`). The control's class keeps only layout, state and variation; a class left with no rules is removed.
- A shared component owns every rule for its classes. A feature varies it through its modifier, `data-*` attribute or custom property, never by restyling the class from another sheet.
- A feature-private class carries the feature's name as its prefix when it is new or is already being renamed with the concept it names. Renaming a class or token follows [Naming](#naming).
- A custom property a component reads and a caller may set has a fallback (`var(--figure-wire-color, inherit)`); without one the declaration drops silently.
