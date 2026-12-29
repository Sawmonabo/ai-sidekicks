// The settings page table: each page's note, findable words and controls, and how its body
// arrives. A page's name, on the list and over the page, is `SETTINGS_PAGE_LABELS`.
//
// The screen is a page list and a pane holding the open page. `settingsPagesOn` is the table;
// `SettingsPageRegistry` is what one mount of the screen composes from it, so no window inherits
// another's pages. What search does with the words each page declares is `../search.ts`.

import { createElement } from "react";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

import { KeyedRegistry } from "#renderer/lib/keyed-registry.js";
import { Body as BrowserPage } from "./browser/body.js";
import { Body as DevicesPage } from "./devices/Body.js";
import { Body as McpServersPage } from "./mcp-servers/body.js";
import { Body as NotificationsPage } from "./notifications/Body.js";
import { ProjectsPage } from "./projects/ProjectsPage.js";
import { Body as ProvidersPage } from "./providers/body.js";
import { AppearancePage } from "./appearance/AppearancePage.js";
import { APPEARANCE_CONTROLS } from "./appearance/controls.js";
import { MCP_CONTROLS } from "./mcp-servers/controls.js";
import {
  DEVICE_NOTIFICATION_KEYWORDS,
  NOTIFICATION_CONTROLS,
  WEB_NOTIFICATION_CONTROLS,
  WEB_MOMENTS,
} from "./notifications/controls.js";
import { BROWSER_CONTROLS } from "./browser/controls.js";
import { deviceControlList } from "./devices/controls.js";
import { GENERAL_CONTROLS, generalControlListOn } from "./general/controls.js";
import { GeneralPage } from "./general/GeneralPage.js";
import { KEYBOARD_CONTROLS } from "./keyboard/controls.js";
import { KeyboardPage } from "./keyboard/KeyboardPage.js";
import { PROJECT_CONTROLS } from "./projects/controls.js";
import {
  ACCOUNT_MAINTENANCE,
  COMMAND_APPROVALS,
  GIT_APPROVAL_CONTROLS,
  RESET_APPROVALS,
  SHARED_SHELL_CONTROL,
  YOLO_APPROVAL_CONTROLS,
} from "./providers/controls.js";
import { runtimeControlList, supervisorControls } from "./runtime/controls.js";
import { RuntimePage } from "./runtime/RuntimePage.js";
import type { SettingsControl, SettingsPageRender } from "../types.js";
import { SETTINGS_PAGE_IDS, type SettingsPageId } from "#renderer/routing/settings-page-ids.js";

/** One registered page, as the page list, the pane and search read it. */
export interface SettingsPageDescriptor {
  readonly pageId: SettingsPageId;
  /**
   * Other words a person may type for this page.
   *
   * Search finds the page on its name or any of these, so "shortcut" finds the Keyboard page.
   */
  readonly keywords: readonly string[];
  /** The one line under the heading saying what the page is and where its values are kept. */
  readonly note: string;
  /** The controls search finds on this page, in the order the page draws them. */
  readonly controls: readonly SettingsControl[];
  readonly render: SettingsPageRender;
}

/**
 * The pages one mount of the Settings screen holds, keyed by page.
 *
 * A second claim on a page throws rather than replacing it.
 */
export class SettingsPageRegistry {
  readonly #descriptorsByPageId = new KeyedRegistry<SettingsPageId, SettingsPageDescriptor>({
    duplicatePolicy: "throw",
    describeWhat: "settings page",
    duplicateHint: "the settings pane renders one body per page, in page-list order",
  });

  public register(page: SettingsPageRegistration): void {
    this.#descriptorsByPageId.register(page.pageId, { ...page, controls: page.controls ?? [] });
  }

  public descriptorFor(pageId: SettingsPageId): SettingsPageDescriptor | undefined {
    return this.#descriptorsByPageId.get(pageId);
  }

  /** Which pages are registered, in page-list order rather than registration order. */
  public registeredPageIds(): readonly SettingsPageId[] {
    return SETTINGS_PAGE_IDS.filter((pageId) => this.#descriptorsByPageId.has(pageId));
  }

  /** Every registered page, in page-list order. Search's input. */
  public entries(
    additional?: Partial<Record<SettingsPageId, readonly SettingsControl[]>>,
  ): readonly SettingsPageDescriptor[] {
    return this.registeredPageIds()
      .map((pageId) => this.#descriptorsByPageId.get(pageId))
      .filter((descriptor): descriptor is SettingsPageDescriptor => descriptor !== undefined)
      .map((page) => {
        const controls = additional?.[page.pageId];
        if (!controls?.length) return page;
        const before =
          page.pageId === "providers"
            ? 0
            : page.pageId === "general"
              ? page.controls.indexOf(GENERAL_CONTROLS.checkForUpdatesAutomatically)
              : page.controls.length;
        if (before === -1) return page;
        return {
          ...page,
          controls: [
            ...page.controls.slice(0, before),
            ...controls,
            ...page.controls.slice(before),
          ],
        };
      });
  }
}

/**
 * A registry holding every page on this host, composed for one mount of the screen.
 *
 * A fresh registry per call, so a second window composes its own set and a suite renders
 * against a registry it owns.
 */
export function composeSettingsPages(bridge: PlatformBridge): SettingsPageRegistry {
  const registry = new SettingsPageRegistry();
  for (const page of settingsPagesOn(bridge)) {
    registry.register(page);
  }
  return registry;
}

/**
 * The settings pages in page-list order. Search finds a control by the words drawn on this host.
 */
export function settingsPagesOn(bridge: PlatformBridge): readonly SettingsPageRegistration[] {
  return [
    {
      pageId: "general",
      keywords: ["version", "about", "build", "update", "upgrade"],
      note: "App version, updates and new session defaults",
      controls: generalControlListOn(bridge),
      render: (context) => createElement(GeneralPage, { context }),
    },
    {
      pageId: "providers",
      controls: [
        ...Object.values(ACCOUNT_MAINTENANCE),
        COMMAND_APPROVALS,
        SHARED_SHELL_CONTROL,
        ...YOLO_APPROVAL_CONTROLS,
        ...GIT_APPROVAL_CONTROLS,
        RESET_APPROVALS,
      ],
      keywords: [
        "provider",
        "credentials",
        "sign in",
        "sign out",
        "rename account",
        "remove account",
        "import memories",
        "usage",
        "login",
        "billing",
        "quota",
        "rate limit",
        "default account",
        "readiness",
        "helper limits",
        "max parallel sidekicks",
        "max sidekick depth",
        "compaction",
        "advisor",
        "output style",
        "standing rules",
        "protected paths",
        "command approvals",
        "permissions",
        "sandbox",
        "shared shell",
      ],
      note: "Manage provider commands, accounts and approvals",
      render: (context) => createElement(ProvidersPage, context),
    },
    {
      pageId: "mcp-servers",
      controls: Object.values(MCP_CONTROLS),
      keywords: [
        "tools",
        "servers",
        "model context protocol",
        "governance",
        "overrides",
        "reconnect",
        "authorize",
        "check all servers",
        "status",
      ],
      note: "Check connections and choose which tools sidekicks can use",
      render: () => createElement(McpServersPage),
    },
    {
      pageId: "projects",
      keywords: ["repositories", "clone", "worktree", "environment variables", "branch names"],
      note: "Repository locations, attached projects, worktree setup and environment variables",
      controls: Object.values(PROJECT_CONTROLS),
      render: (context) => createElement(ProjectsPage, context),
    },
    {
      pageId: "browser",
      keywords: ["web", "site data", "cookies", "storage", "clear"],
      note: "What the browser inside the app remembers, and whether sidekicks can drive it",
      controls: Object.values(BROWSER_CONTROLS),
      render: (context) => createElement(BrowserPage, context),
    },
    {
      pageId: "keyboard",
      keywords: [
        "shortcut",
        "chord",
        "hotkey",
        "binding",
        "keys",
        "palette",
        "accelerator",
        "rebind",
      ],
      note: "Every key the app answers to. Change any of them.",
      controls: Object.values(KEYBOARD_CONTROLS),
      render: () => createElement(KeyboardPage),
    },
    {
      pageId: "appearance",
      keywords: ["theme", "dark", "light", "color", "scheme", "contrast", "display"],
      note: "How the app looks",
      controls: Object.values(APPEARANCE_CONTROLS),
      render: (context) => createElement(AppearancePage, context),
    },
    {
      pageId: "notifications",
      keywords: bridge.webNotifications
        ? DEVICE_NOTIFICATION_KEYWORDS
        : [
            ...DEVICE_NOTIFICATION_KEYWORDS,
            "webhook",
            "mail server",
            "signing secret",
            "Microsoft",
            "password",
          ],
      note: "When the app tells you something is waiting",
      controls: bridge.webNotifications
        ? WEB_NOTIFICATION_CONTROLS
        : Object.values(NOTIFICATION_CONTROLS).flatMap((control) =>
            control === NOTIFICATION_CONTROLS.address ? [control, ...WEB_MOMENTS] : [control],
          ),
      render: (context) => createElement(NotificationsPage, context),
    },
    {
      pageId: "runtime",
      keywords: [
        "background service",
        "runtime",
        ...(supervisorControls(bridge.daemon) ? ["restart", "stop"] : []),
        "connection",
      ],
      note: "Background service, folder access, storage and port",
      controls: runtimeControlList(bridge),
      render: (context) => createElement(RuntimePage, { context }),
    },
    {
      pageId: "devices",
      keywords: [
        "hosted account",
        "login",
        "remote control",
        "phone",
        "link a device",
        "passkeys",
        "shared ports",
      ],
      note: "Computers and devices linked to reach sessions remotely",
      // A browser follows the signed machine name with the other live search rows.
      controls: bridge.web ? [] : deviceControlList(bridge),
      render: (context) => createElement(DevicesPage, context),
    },
  ];
}

// The deferred Settings screen loads the page components together so a switch draws
// the heading and controls in the same commit. Only the active page mounts.
type SettingsPageRegistration = Omit<SettingsPageDescriptor, "controls"> & {
  readonly controls?: readonly SettingsControl[];
};
