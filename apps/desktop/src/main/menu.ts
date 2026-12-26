// One static template of Electron's own role menus; the operating system supplies the menus around
// File, Edit, View and Window, the About panel's options and the development shortcuts. The
// View menu carries the color-scheme choice with the one in force ticked, so the template is
// rebuilt whenever the scheme in force changes, which a pick does at the press. A pick that could
// not be saved stays in force and ticked until the next launch, main's diagnostic log says why,
// and Settings › Appearance draws the line under its scheme tiles. About is the system's
// own panel, filled once before the first install with the running app's name and version. A
// development build's View menu targets the console even when a Preview page holds focus.

import { app, Menu, type MenuItemConstructorOptions } from "electron";

import { SYSTEM_SCHEME_PREFERENCE, type SchemePreference } from "#shared/color-scheme.js";
import { CLOSE_VIEW_KEY } from "#shared/chord.js";

import type { MenuKey } from "#shared/preload-api.js";
import type { KeptAppearance } from "./appearance/kept-record.js";
import type { ApplicationMenuParts, MainOperatingSystem } from "./operating-system/contract.js";
import type { OpenWindows } from "./windows/registry.js";
import type { MainDiagnosticLog } from "./services/diagnostic-log.js";
import type { InstallLocation } from "./services/resource-file.js";
import { describeFailure } from "#shared/failure-message.js";

/** Read each installed accelerator, letting a person's system shortcut take precedence. */
export function readMenuKeys(): readonly MenuKey[] {
  const keys: MenuKey[] = [];
  function visit(menu: Menu, title: string): void {
    for (const row of menu.items) {
      const label = row.label.replace(/&&|&(?=\S)/gu, (mark) => (mark === "&&" ? "&" : ""));
      if (row.submenu) visit(row.submenu, label);
      const accelerator = row.userAccelerator || row.accelerator;
      if (!accelerator) continue;
      const chord = accelerator
        .replace(/(?:commandorcontrol|cmdorctrl)\+/gi, "$mod+")
        .replace(/(?:command|cmd|super)\+/gi, "Meta+");
      keys.push({ chord, label, menu: title });
    }
  }
  const menu = Menu.getApplicationMenu();
  if (!menu) throw new Error("The application menu is unavailable.");
  visit(menu, app.getName());
  return keys;
}

/** The View menu's scheme rows, in the order the Appearance page lists them. */
const SCHEME_CHOICES: readonly { readonly scheme: SchemePreference; readonly label: string }[] = [
  { scheme: SYSTEM_SCHEME_PREFERENCE, label: "System" },
  { scheme: "light", label: "Light" },
  { scheme: "dark", label: "Dark" },
];

/**
 * Fills the About panel, builds and installs the application menu, and rebuilds the menu when the
 * scheme in force changes. Call once, inside `app.whenReady()`, after the renderer protocol is
 * installed, so no accelerator can fire against an uninstalled scheme. A pick that could not be
 * saved is written to `log`; `openWindows` handles window and development actions,
 * `location` finds a file the About panel shows, and `operatingSystem` supplies the
 * system's menus and panel options.
 */
export function installApplicationMenu(
  appearance: Pick<KeptAppearance, "scheme" | "chooseScheme" | "subscribe">,
  log: Pick<MainDiagnosticLog, "write">,
  openWindows: Pick<OpenWindows, "runDevelopmentAction" | "requestWindowAction">,
  location: InstallLocation,
  operatingSystem: Pick<MainOperatingSystem, "applicationMenu">,
): void {
  const menuParts = operatingSystem.applicationMenu;
  app.setAboutPanelOptions({
    applicationName: app.getName(),
    applicationVersion: app.getVersion(),
    ...menuParts.aboutPanelOptions(app.getVersion(), location),
  });
  const developmentRows: MenuItemConstructorOptions[] = [];
  if (import.meta.env.DEV && menuParts.developmentKeys) {
    const keys = menuParts.developmentKeys;
    const row = (label: string, action: keyof typeof keys): MenuItemConstructorOptions => ({
      label,
      accelerator: keys[action],
      click: (_menuItem, chosenWindow) => {
        openWindows.runDevelopmentAction(chosenWindow, action).catch((failure: unknown) => {
          log.write({
            level: "error",
            source: "main/menu",
            message: `${label} failed: ${describeFailure(failure)}`,
          });
        });
      },
    });
    developmentRows.push(
      { type: "separator" },
      row("Reload", "reload"),
      row("Force Reload", "forceReload"),
      row("Toggle Developer Tools", "toggleDeveloperTools"),
    );
  }
  let tickedScheme = appearance.scheme;
  const install = (): void => {
    tickedScheme = appearance.scheme;
    Menu.setApplicationMenu(
      Menu.buildFromTemplate(
        applicationMenuTemplate(menuParts, appearance, pick, developmentRows, openWindows),
      ),
    );
  };
  const pick = (scheme: SchemePreference): void => {
    appearance.chooseScheme(scheme).catch((failure: unknown) => {
      log.write({
        level: "error",
        source: "main/menu",
        message:
          `the View menu's ${scheme} color scheme was not saved, so it lasts until the next ` +
          `launch: ${describeFailure(failure)}`,
      });
    });
  };
  install();
  // The record also changes with the text size, the width and the theme, which the menu omits.
  appearance.subscribe(() => {
    if (appearance.scheme !== tickedScheme) {
      install();
    }
  });
}

function applicationMenuTemplate(
  menuParts: ApplicationMenuParts,
  appearance: Pick<KeptAppearance, "scheme">,
  pick: (scheme: SchemePreference) => void,
  developmentRows: readonly MenuItemConstructorOptions[],
  windows: Pick<OpenWindows, "requestWindowAction">,
): MenuItemConstructorOptions[] {
  return [
    ...menuParts.leadingMenus,
    {
      label: "File",
      submenu: [
        {
          label: "New window",
          click: () => windows.requestWindowAction("new"),
        },
        {
          label: "Close",
          accelerator: `CommandOrControl+${CLOSE_VIEW_KEY.toUpperCase()}`,
          click: () => windows.requestWindowAction("close"),
        },
        ...menuParts.fileMenuEnd,
      ],
    },
    { role: "editMenu" },
    {
      label: "View",
      submenu: [
        ...SCHEME_CHOICES.map(
          ({ scheme, label }): MenuItemConstructorOptions => ({
            label,
            type: "radio",
            checked: appearance.scheme === scheme,
            click: () => {
              pick(scheme);
            },
          }),
        ),
        { type: "separator" },
        { role: "togglefullscreen" },
        ...developmentRows,
      ],
    },
    menuParts.windowMenu,
    ...menuParts.trailingMenus(app.getName()),
  ];
}
