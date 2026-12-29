import {
  Menu,
  type ContextMenuParams,
  type MenuItemConstructorOptions,
  type WebContents,
} from "electron";
import { classifyNavigation } from "#main/windows/navigation.js";

/** Main's local link actions. A queued copy stays with its originating preview. */
export interface PageLinks {
  readonly copy: (text: string, sender: WebContents) => Promise<void>;
  readonly open: (address: string) => Promise<void>;
}

/** Only a local press may show the menu or invoke OS actions. */
export function installPageMenu(
  contents: WebContents,
  links: PageLinks,
  isRelayed: (params: ContextMenuParams) => boolean,
  onFailure: (message: string) => void,
  navigate: ((kind: "back" | "forward" | "reload") => void) | undefined,
): void {
  contents.on("context-menu", (event, params) => {
    event.preventDefault();
    if (isRelayed(params)) return;
    const { editFlags, linkURL, x, y, isEditable } = params;
    const items: MenuItemConstructorOptions[] = [];
    if (navigate)
      items.push(
        {
          label: "Back",
          enabled: contents.navigationHistory.canGoBack(),
          click: () => {
            navigate("back");
          },
        },
        {
          label: "Forward",
          enabled: contents.navigationHistory.canGoForward(),
          click: () => {
            navigate("forward");
          },
        },
        {
          label: "Reload",
          click: () => {
            navigate("reload");
          },
        },
        { type: "separator" },
      );
    if (isEditable)
      items.push({
        label: "Cut",
        enabled: editFlags.canCut,
        click: () => {
          contents.cut();
        },
      });
    items.push({
      label: "Copy",
      enabled: editFlags.canCopy,
      click: () => {
        contents.copy();
      },
    });
    if (isEditable)
      items.push({
        label: "Paste",
        enabled: editFlags.canPaste,
        click: () => {
          contents.paste();
        },
      });
    items.push({
      label: "Select all",
      enabled: editFlags.canSelectAll,
      click: () => {
        contents.selectAll();
      },
    });
    if (linkURL !== "")
      items.push({
        label: "Copy link",
        click: () => {
          void links.copy(linkURL, contents).catch(() => {
            onFailure("Couldn’t copy the link.");
          });
        },
      });
    const address = linkURL || contents.getURL();
    if (classifyNavigation(address, []).kind === "external")
      items.push({
        label: "Open in the default browser",
        click: () => {
          void links.open(address).catch(() => {
            onFailure("Couldn’t open the address in the default browser.");
          });
        },
      });
    items.push(
      { type: "separator" },
      {
        label: "Inspect",
        click: () => {
          contents.inspectElement(x, y);
        },
      },
    );
    Menu.buildFromTemplate(items).popup();
  });
}
