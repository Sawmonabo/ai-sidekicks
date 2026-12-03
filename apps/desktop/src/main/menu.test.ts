// The View menu reports a scheme it could not save. Developer tools are only offered in a
// development build.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  DEFAULT_APPEARANCE_RECORD,
  THEME_GROUNDS,
  type AppearanceRecord,
} from "#shared/appearance.js";
import { createElectronMock, type MenuTemplateItem } from "#test/helpers/electron/mock/module.js";

import type { MainDiagnosticEntry } from "./services/diagnostic-log.js";
import type { InstallLocation } from "./services/resource-file.js";

const electronMock = createElectronMock();

vi.mock("electron", () => electronMock.moduleExports);

beforeEach(() => {
  electronMock.reset();
});

/** A development checkout: this folder sits two below the package, as main's built entry does. */
const CHECKOUT: InstallLocation = {
  isPackaged: false,
  mainBundleFolder: import.meta.dirname,
  resourcesPath: "/unused-in-a-checkout",
};

/** Installs the menu on macOS with a callback that records the chosen window. */
async function installDevToolsMenu() {
  const toggleDeveloperTools = vi.fn();
  const { installApplicationMenu } = await import("./menu.js");
  const { MAC_MAIN_OPERATING_SYSTEM } = await import("./operating-system/mac.js");
  installApplicationMenu(
    { scheme: "system", chooseScheme: () => Promise.resolve(), subscribe: () => () => {} },
    { write: () => {} },
    { announceUnkeptScheme: () => {}, toggleDeveloperTools },
    CHECKOUT,
    MAC_MAIN_OPERATING_SYSTEM,
  );
  return {
    template: electronMock.installedMenuTemplates.at(-1) ?? [],
    toggleDeveloperTools,
  };
}

/** The View menu's scheme rows in the menu installed last, by label. */
function installedSchemeRows(): readonly MenuTemplateItem[] {
  const view = electronMock.installedMenuTemplates.at(-1)?.find((item) => item.label === "View");
  return (view?.submenu ?? []).filter((item) => item.type === "radio");
}

/** The label of the row ticked in the menu installed last. */
function tickedScheme(): string | undefined {
  return installedSchemeRows().find((row) => row.checked === true)?.label;
}

/** Clicks the scheme row labeled `label` in the menu installed last. */
function clickScheme(label: string): void {
  const row = installedSchemeRows().find((candidate) => candidate.label === label);
  (row?.click ?? expect.fail(`the View menu has a ${label} row`))();
}

describe("the View menu's color scheme", () => {
  it("moves its tick once a pick is written, and puts it back, logged and announced, when one is not", async () => {
    const { KeptAppearance } = await import("./appearance/kept-record.js");
    const { installApplicationMenu } = await import("./menu.js");
    const { MAC_MAIN_OPERATING_SYSTEM } = await import("./operating-system/mac.js");
    const writes: { land: () => void; fail: (failure: Error) => void }[] = [];
    const appearance = new KeptAppearance({
      file: {
        readSync: () => DEFAULT_APPEARANCE_RECORD,
        write: (_record: AppearanceRecord) =>
          new Promise<void>((resolve, reject) => {
            writes.push({ land: resolve, fail: reject });
          }),
      },
      nativeTheme: electronMock.nativeTheme as never,
    });
    const logged: MainDiagnosticEntry[] = [];
    const announceUnkeptScheme = vi.fn();
    installApplicationMenu(
      appearance,
      { write: (entry) => logged.push(entry) },
      { announceUnkeptScheme, toggleDeveloperTools: () => {} },
      CHECKOUT,
      MAC_MAIN_OPERATING_SYSTEM,
    );
    expect(tickedScheme()).toBe("System");

    clickScheme("Dark");
    writes[0]?.land();
    await vi.waitFor(() => {
      expect(tickedScheme()).toBe("Dark");
    });
    expect(announceUnkeptScheme).not.toHaveBeenCalled();

    const installedBefore = electronMock.installedMenuTemplates.length;
    clickScheme("Light");
    writes[1]?.fail(new Error("no space left on device"));
    await vi.waitFor(() => {
      expect(electronMock.installedMenuTemplates.length).toBe(installedBefore + 1);
    });

    expect(tickedScheme()).toBe("Dark");
    expect(appearance.scheme).toBe("dark");
    expect(logged).toMatchObject([
      { level: "error", source: "main/menu", message: expect.stringContaining("no space left") },
    ]);
    expect(announceUnkeptScheme).toHaveBeenCalledOnce();

    const installedBeforeTextSize = electronMock.installedMenuTemplates.length;
    const textSizeKept = appearance.choose(
      { theme: "meridian", scheme: "dark", textSize: 20, transcriptWidth: 57.5 },
      THEME_GROUNDS.meridian,
    );
    writes[2]?.land();
    await textSizeKept;
    expect(appearance.record.textSize).toBe(20);
    expect(electronMock.installedMenuTemplates.length).toBe(installedBeforeTextSize);
  });
});

describe("the developer tools row", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
  });

  /** Every row of `template`, all levels flattened. */
  function flattenRows(template: readonly MenuTemplateItem[]): MenuTemplateItem[] {
    const rows: MenuTemplateItem[] = [];
    const pending = [...template];
    for (let row = pending.pop(); row !== undefined; row = pending.pop()) {
      rows.push(row);
      pending.push(...(row.submenu ?? []));
    }
    return rows;
  }

  it("opens the chosen window's tools in development and exposes no menu action in release", async () => {
    vi.stubEnv("DEV", true);
    const development = await installDevToolsMenu();
    const row = flattenRows(development.template).find(
      (candidate) => candidate.label === "Toggle Developer Tools",
    );
    const chosenWindow = { id: 7 };
    expect(row?.click).toBeTypeOf("function");
    row?.click?.(row, chosenWindow);
    expect(development.toggleDeveloperTools).toHaveBeenCalledExactlyOnceWith(chosenWindow);

    vi.stubEnv("DEV", false);
    const rows = flattenRows((await installDevToolsMenu()).template);
    expect(rows.some((candidate) => candidate.label === "Toggle Developer Tools")).toBe(false);
    expect(rows.some((candidate) => candidate.role === "toggleDevTools")).toBe(false);
  });
});
