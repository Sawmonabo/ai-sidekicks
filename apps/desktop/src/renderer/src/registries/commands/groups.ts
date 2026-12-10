// The groups Settings › Keyboard lists its rows under, and the order of the rows within each. It
// imports nothing from this folder, so the registry, the features and the page share it without an
// import cycle.

/** The group of the acts on sessions: the sessions list, moving through sessions and a turn's keys. */
export const SESSIONS_COMMAND_GROUP = "Sessions";

/**
 * The rows of each group in the order Settings › Keyboard lists them, by title. A row a group does
 * not list follows the listed ones, by title, and a title with no row yet takes its place when its
 * row arrives. A group whose rows are not yet gathered under it is listed when they are.
 */
export const GROUP_ROW_ORDER: Readonly<Record<string, readonly string[]>> = {
  [SESSIONS_COMMAND_GROUP]: [
    "Sessions list",
    "Search sessions",
    "Search all sessions",
    "New session",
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
    "Send message",
    "Search sent messages",
    "Move to background",
    "Interrupt",
    "Interrupt everything",
  ],
};
