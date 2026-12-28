// The sessions feature's public entry: the registrations `app/` calls, the session screen
// component `app/` hands the transcript's screen registration to mount, whether a window's focus
// is in a pane, which the window's chords read, and the widths a pane's own window opens at,
// which `app/` hands main.

export { SessionDestinationsProvider } from "./SessionDestinationsProvider.js";
export { SessionTransferDialog } from "./transfer/SessionTransferDialog.js";
export { SessionList } from "./components/SessionList.js";
export { SessionSearch } from "./search/SessionSearch.js";
export { registerSessionSearch } from "./contributions/search.js";
export { registerPaneLayoutCommands } from "./contributions/commands.js";
export { registerSessionsScreen } from "./contributions/screens.js";
export { useIsFocusInPane } from "./pane-layout/hooks/useIsFocusInPane.js";
export { paneWindowSizesPx } from "./pane-layout/widths.js";
export { SessionScreen } from "./SessionScreen.js";
export { RunningCommands } from "./components/RunningCommands.js";
export { DetachedPane } from "./pane-layout/components/DetachedPane.js";
