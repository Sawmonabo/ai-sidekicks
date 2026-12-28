/** One name for the palette, the menu and an open that the pane has to refuse. */
export const OPEN_INSPECTOR_COMMAND = {
  id: "paneLayout.openInspector",
  title: "Inspector",
  name: "Open inspector",
} as const;

/** The identifier used for shortcut hints and command dispatch. */
export const OPEN_INSPECTOR_COMMAND_ID: typeof OPEN_INSPECTOR_COMMAND.id =
  OPEN_INSPECTOR_COMMAND.id;
