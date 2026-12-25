import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { PANE_LAYOUT_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";

/** The active page's developer tools, shared by both bindings. */
export const INSPECT_COMMAND_ID = "preview.inspect";
/** The keyboard table and the page both locate the active pane by this attribute. */
export const PREVIEW_SELECTOR = "[data-preview-pane]";
const inspectors = new WeakMap<Element, () => void>();

/** Keep the current page scoped to its own mounted pane. */
export function offerInspector(root: Element, inspect: () => void): () => void {
  inspectors.set(root, inspect);
  return () => {
    inspectors.delete(root);
  };
}

/** Inspect follows the app's keybindings, including while editing the address. */
export function registerPreviewKeys(registry: CommandContributionRegistry): void {
  const when = "previewFocused";
  registry.contribute({
    owner: "preview",
    commands: [
      {
        id: INSPECT_COMMAND_ID,
        title: "Inspect",
        description:
          "Opens or closes the previewed page's developer tools, inside Preview, while the focus is in Preview.",
        group: PANE_LAYOUT_COMMAND_GROUP,
        when,
        run: () => {
          const pane = readCommandWindow()?.activeElement?.closest(PREVIEW_SELECTOR);
          if (pane) inspectors.get(pane)?.();
        },
      },
    ],
    keyBindings: ["$mod+Alt+KeyI", "F12"].map((chord) => ({
      chord,
      commandId: INSPECT_COMMAND_ID,
      answersInTerminal: false,
      when,
      allowInTextInput: true,
    })),
  });
}
