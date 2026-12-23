// The groups Settings › Keyboard lists its rows under, and the order of the rows within each. It
// imports nothing from this folder, so the registry, the features and the page share it without an
// import cycle.

/**
 * The group of a session's panes. One binding, because the group is also a palette match field and
 * two spellings would split the rows across two categories.
 */
export const PANE_LAYOUT_COMMAND_GROUP = "Panes";

/** The group of the acts on sessions: the sessions list, moving through sessions and a turn's keys. */
export const SESSIONS_COMMAND_GROUP = "Sessions";

/** The picker command shared by the window shortcut and the empty sessions view. */
export const NEW_SESSION_COMMAND = { id: "frame.newSession", title: "New session" } as const;

/**
 * The rows of each group in the order Settings › Keyboard lists them, by title. A row a group does
 * not list follows the listed ones, by title, and a title with no row yet takes its place when its
 * row arrives. A group whose rows are not yet gathered under it is listed when they are.
 */
export const GROUP_ROW_ORDER: Readonly<Record<string, readonly string[]>> = {
  [PANE_LAYOUT_COMMAND_GROUP]: [
    "Review",
    "Preview",
    "Inspect",
    "Terminal",
    "Sidekicks",
    "Inspector",
    "Open in new window",
    "Move pane left",
    "Move pane right",
    "Move terminal up",
    "Move terminal down",
    "Scroll terminal up",
    "Scroll terminal down",
    "Scroll terminal to top",
    "Scroll terminal to bottom",
    "Scroll terminal up one line",
    "Scroll terminal down one line",
    "Next file",
    "Previous file",
  ],
  [SESSIONS_COMMAND_GROUP]: [
    "Sessions list",
    "Search sessions",
    "Search all sessions",
    NEW_SESSION_COMMAND.title,
    "Next session",
    "Previous session",
    "Focus session on the left",
    "Focus session on the right",
    "Open session 1",
    "Open session 2",
    "Open session 3",
    "Open session 4",
    "Open session 5",
    "Open session 6",
    "Open session 7",
    "Open session 8",
    "Open session 9",
    "Previous ask",
    "Next ask",
    "Focus message box",
    "Send message",
    "Search sent messages",
    "Move to background",
    "Interrupt",
    "Interrupt everything",
  ],
  Find: ["Find in this session", "Next match", "Previous match", "Close find"],
  App: [
    "Command palette",
    "New window",
    "Open Settings",
    "Open Workflows",
    "Next waiting",
    "Answer this run",
    "Cycle accounts",
  ],
};
