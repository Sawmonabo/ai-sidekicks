// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Plugins: each provider's catalog, what one plugin carries, installing and removing it, the installed list, marketplaces, and a plugin's apps per provider account.

import type { ProviderAccountId } from "./provider/account/record.js";
import type { ProviderId } from "./provider/id.js";

/** The largest page a catalog read can request, also used when the caller omits the limit. */
export const PLUGIN_CATALOG_PAGE_LIMIT_MAX = 100 as const;

/**
 * Where a provider lists the plugin, independently of the marketplace's display name.
 */
export type PluginSection = "catalog" | "workspace" | "sharedWithMe";
/**
 * The two ways a person can name a marketplace. Only the folder goes through the chooser.
 */
export type PluginMarketplaceSource =
  | {
      kind: "repository";
      /**
       * The address as entered.
       */
      address: string;
    }
  | {
      kind: "folder";
      /**
       * The path main puts in place of the chooser token.
       */
      folderPath: string;
    };

/**
 * One plugin's names, marketplace and installation state.
 */
export interface PluginSummary {
  /**
   * The provider's id for it.
   */
  id: string;
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * Its provider.
   */
  provider: ProviderId;
  /**
   * Its name.
   */
  name: string;
  /**
   * The name a person reads.
   */
  displayName: string;
  /**
   * Its one-line description.
   */
  description: string;
  /**
   * The marketplace it comes from.
   */
  marketplace: string;
  /**
   * Whether the provider reports it installed.
   */
  installed: boolean;
  /**
   * Whether installing or removing this plugin affects only the signed-in account.
   */
  accountScoped: boolean;
  /**
   * Whether the installed plugin offers editable options.
   */
  hasOptions: boolean;
  /**
   * The provider's reason for being unable to load it.
   */
  loadError?: string;
}
/**
 * How many of each kind of item a plugin carries.
 */
export interface PluginCarriedCounts {
  /**
   * Agents.
   */
  agents: number;
  /**
   * Skills.
   */
  skills: number;
  /**
   * MCP servers.
   */
  mcpServers: number;
  /**
   * Hooks.
   */
  hooks: number;
}
/**
 * A marketplace, including one that currently lists no plugins.
 */
export interface PluginMarketplace {
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * Its provider-assigned name.
   */
  name: string;
  /**
   * Whether the provider allows removing it.
   */
  removable: boolean;
}
/**
 * One catalog row: the plugin, and what it carries.
 */
export interface PluginCatalogEntry {
  /**
   * The provider's id for it.
   */
  id: string;
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * Its provider.
   */
  provider: ProviderId;
  /**
   * Its name.
   */
  name: string;
  /**
   * The name a person reads.
   */
  displayName: string;
  /**
   * Its one-line description.
   */
  description: string;
  /**
   * The marketplace it comes from.
   */
  marketplace: string;
  /**
   * Whether the provider reports it installed.
   */
  installed: boolean;
  /**
   * Whether installing or removing this plugin affects only the signed-in account.
   */
  accountScoped: boolean;
  /**
   * Whether the installed plugin offers editable options.
   */
  hasOptions: boolean;
  /**
   * The provider's reason for being unable to load it.
   */
  loadError?: string;
  /**
   * Where it appears in the provider's catalog.
   */
  section: PluginSection;
  /**
   * Counts when available in the catalog. Otherwise, read the items with `plugin.read`.
   */
  carries?: PluginCarriedCounts;
}
/**
 * `plugin.catalog.list` filters the provider's entire catalog before selecting a page.
 */
export interface PluginCatalogListRequest {
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * Ask for a fresh remote catalog on an explicit refresh of the first page.
   */
  forceRefetch?: true;
  /**
   * The typed filter.
   */
  query?: string;
  /**
   * How many matching plugins to skip. Defaults to zero.
   */
  offset?: number;
  /**
   * The maximum number of matching plugins to return.
   */
  limit?: number;
}
/**
 * A page in section order, with counts for positioning an arbitrary page in the filtered list.
 */
export interface PluginCatalogListResponse {
  /**
   * The selected terminal installation for marketplace changes.
   */
  terminal: string;
  /**
   * The page.
   */
  plugins: PluginCatalogEntry[];
  /**
   * The same page range in the provider's matching marketplaces, including empty ones.
   */
  marketplaces: PluginMarketplace[];
  /**
   * Matches across all sections, including those outside this page.
   */
  total: number;
  /**
   * Matches in Workspace, after the regular catalog.
   */
  workspaceTotal: number;
  /**
   * Matches in Shared with me, after Workspace.
   */
  sharedWithMeTotal: number;
  /**
   * Matching marketplaces, including those outside this page.
   */
  marketplaceTotal: number;
  /**
   * Why some marketplaces could not be included.
   */
  warning?: string;
}
/**
 * One plugin, named by its provider and that provider's id for it: what `plugin.read` and
 * `plugin.uninstall` act on.
 */
export interface PluginRef {
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The provider's id for it.
   */
  id: string;
}
/**
 * `plugin.install`: the plugin to install for the person, with the option values saved before
 * it reaches any session.
 */
export interface PluginInstallRequest {
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The provider's id for it.
   */
  id: string;
  /**
   * Its option values.
   */
  options?: {
    [k: string]: string | undefined;
  };
}
/**
 * One option as declared by a plugin. The service never reads back the value.
 */
export interface PluginOption {
  /**
   * The key to use when submitting values.
   */
  key: string;
  /**
   * The field label.
   */
  title: string;
  /**
   * The plugin's explanation.
   */
  description: string;
  /**
   * Whether to conceal what is typed.
   */
  isSensitive: boolean;
  /**
   * Whether the plugin needs an answer.
   */
  isRequired: boolean;
  /**
   * Whether a value is already stored.
   */
  isSet: boolean;
}
/**
 * Options for an installed plugin, as the provider last read them.
 */
export interface PluginOptionsResponse {
  /**
   * The fields, with which ones have values.
   */
  options: PluginOption[];
}
/**
 * `plugin.options.update`: set only the fields the person supplied.
 */
export interface PluginOptionsUpdateRequest {
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The provider's plugin id.
   */
  id: string;
  /**
   * The submitted answers, never passed as command-line arguments.
   */
  values: {
    [k: string]: string | undefined;
  };
}
/**
 * One item a plugin carries. A driver names a hook by its event in plain words.
 */
export interface PluginItem {
  /**
   * Its name.
   */
  name: string;
  /**
   * Its description, or `null`.
   */
  description: string | null;
}
/**
 * Every item a plugin carries, by kind.
 */
export interface PluginCarriedItems {
  /**
   * Agents.
   */
  agents: PluginItem[];
  /**
   * Skills.
   */
  skills: PluginItem[];
  /**
   * MCP servers.
   */
  mcpServers: PluginItem[];
  /**
   * Hooks.
   */
  hooks: PluginItem[];
}
/**
 * Where a plugin comes from: its marketplace, and for a plugin fetched from elsewhere, the
 * repository and the commit it was fetched at, always together.
 */
export interface PluginSource {
  /**
   * Its marketplace.
   */
  marketplace: string;
  /**
   * The repository it was fetched from.
   */
  repository?: string;
  /**
   * The commit it was fetched at.
   */
  commit?: string;
}
/**
 * What one plugin carries, each item by name and description, and its source.
 */
export interface PluginReadResponse {
  /**
   * What it carries.
   */
  items: PluginCarriedItems;
  /**
   * Where it comes from.
   */
  source: PluginSource;
  /**
   * Fields to fill in before installation.
   */
  options: PluginOption[];
  /**
   * Whether the app links for this plugin can be read per account.
   */
  hasApps: boolean;
}
/**
 * The installed plugin. An install reaches a live session the way a saved agent does.
 */
export interface PluginInstallResponse {
  /**
   * The plugin.
   */
  plugin: PluginSummary;
}
/**
 * A removal's answer.
 */
export interface PluginUninstallResponse {
  /**
   * Always true.
   */
  uninstalled: true;
}
/**
 * `plugin.installed.list`: the installed plugins of one provider, or of every provider when
 * `provider` is absent.
 */
export interface PluginInstalledListRequest {
  /**
   * The provider.
   */
  provider?: ProviderId;
  /**
   * The typed filter.
   */
  query?: string;
  /**
   * How many matching plugins to skip. Defaults to zero.
   */
  offset?: number;
  /**
   * The maximum number of matching plugins to return.
   */
  limit?: number;
  /**
   * Reuse the current terminal read for paging and filtering an installed-only view.
   */
  reuse?: true;
}
/**
 * The provider's installed plugins, including those installed in the terminal.
 */
export interface PluginInstalledListResponse {
  /**
   * The selected installation when the caller asked for one provider.
   */
  terminal?: string;
  /**
   * The plugins.
   */
  plugins: PluginSummary[];
  /**
   * Matching installations before paging.
   */
  total: number;
}
/**
 * `plugin.marketplace.add`: adds a marketplace by a repository address or a folder, through the
 * provider's own command. A folder is picked with the platform's own chooser; the desktop main
 * process puts its path in place of the chooser's token. Each provider's official marketplace is
 * there without adding it.
 */
export interface PluginMarketplaceAddRequest {
  /**
   * The selected terminal installation for marketplace changes.
   */
  terminal: string;
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The repository address or folder.
   */
  source: PluginMarketplaceSource;
}
/**
 * The name the provider gave the added marketplace.
 */
export interface PluginMarketplaceAddResponse {
  /**
   * The marketplace's name.
   */
  name: string;
}
/**
 * `plugin.marketplace.remove`: removes a marketplace by the name its provider gave it.
 */
export interface PluginMarketplaceRemoveRequest {
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The marketplace's name.
   */
  name: string;
}
/**
 * A marketplace removal's answer.
 */
export interface PluginMarketplaceRemoveResponse {
  /**
   * Always true.
   */
  removed: true;
}
/**
 * `plugin.app.list`: a plugin's apps, on a provider whose plugins carry them. An app is a tool
 * server its provider hosts, reached through a provider account's sign-in, so its link is kept
 * per account and every linked app reaches every session on that account without loading
 * anything.
 */
export interface PluginAppListRequest {
  /**
   * The reviewed installation and the provider's identity for this source.
   */
  revision: string;
  /**
   * The provider, one whose plugins carry apps.
   */
  provider: ProviderId;
  /**
   * The plugin.
   */
  pluginId: string;
  /**
   * Ask the provider to refresh account links when the user returns from the browser.
   */
  forceRefetch: boolean;
}
/**
 * One provider account's link to an app. `connectUrl` is the app's page on the provider's site,
 * where the person links it while signed in as that account; the view opens it in the browser and
 * reads the list again when the window regains focus.
 */
export interface PluginAppAccountLink {
  /**
   * The account.
   */
  providerAccountId: ProviderAccountId;
  /**
   * The account label to show when there is more than one.
   */
  name: string;
  /**
   * Whether the app is linked on it.
   */
  linked: boolean;
  /**
   * The app's page on the provider's site.
   */
  connectUrl?: string;
  /**
   * Why this account cannot link an app, in the provider's words.
   */
  unavailable?: string;
}
/**
 * One app a plugin carries, and its link on each account of its provider.
 */
export interface PluginApp {
  /**
   * The app.
   */
  appId: string;
  /**
   * Its name.
   */
  name: string;
  /**
   * Its link on each account.
   */
  accounts: PluginAppAccountLink[];
}
/**
 * The plugin's apps.
 */
export interface PluginAppListResponse {
  /**
   * The apps.
   */
  apps: PluginApp[];
}

/** The methods of {@link PLUGIN_METHOD_DESCRIPTORS}, each with its kind. */
export interface PluginMethodDescriptors {
  readonly "plugin.catalog.list": {
    readonly method: "plugin.catalog.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.read": {
    readonly method: "plugin.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.options.read": {
    readonly method: "plugin.options.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.options.update": {
    readonly method: "plugin.options.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.install": {
    readonly method: "plugin.install";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.uninstall": {
    readonly method: "plugin.uninstall";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.installed.list": {
    readonly method: "plugin.installed.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.marketplace.add": {
    readonly method: "plugin.marketplace.add";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.marketplace.remove": {
    readonly method: "plugin.marketplace.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "plugin.app.list": {
    readonly method: "plugin.app.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PLUGIN_METHOD_DESCRIPTORS}. */
export interface PluginMethodTypes {
  readonly "plugin.catalog.list": {
    readonly params: PluginCatalogListRequest;
    readonly result: PluginCatalogListResponse;
  };
  readonly "plugin.read": { readonly params: PluginRef; readonly result: PluginReadResponse };
  readonly "plugin.options.read": {
    readonly params: PluginRef;
    readonly result: PluginOptionsResponse;
  };
  readonly "plugin.options.update": {
    readonly params: PluginOptionsUpdateRequest;
    readonly result: PluginOptionsResponse;
  };
  readonly "plugin.install": {
    readonly params: PluginInstallRequest;
    readonly result: PluginInstallResponse;
  };
  readonly "plugin.uninstall": {
    readonly params: PluginRef;
    readonly result: PluginUninstallResponse;
  };
  readonly "plugin.installed.list": {
    readonly params: PluginInstalledListRequest;
    readonly result: PluginInstalledListResponse;
  };
  readonly "plugin.marketplace.add": {
    readonly params: PluginMarketplaceAddRequest;
    readonly result: PluginMarketplaceAddResponse;
  };
  readonly "plugin.marketplace.remove": {
    readonly params: PluginMarketplaceRemoveRequest;
    readonly result: PluginMarketplaceRemoveResponse;
  };
  readonly "plugin.app.list": {
    readonly params: PluginAppListRequest;
    readonly result: PluginAppListResponse;
  };
}
/** The `plugin.*` methods. */
export const PLUGIN_METHOD_DESCRIPTORS: PluginMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "plugin.catalog.list": /* @__PURE__ */ Object.freeze({
    method: "plugin.catalog.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.read": /* @__PURE__ */ Object.freeze({
    method: "plugin.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.options.read": /* @__PURE__ */ Object.freeze({
    method: "plugin.options.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.options.update": /* @__PURE__ */ Object.freeze({
    method: "plugin.options.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.install": /* @__PURE__ */ Object.freeze({
    method: "plugin.install",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.uninstall": /* @__PURE__ */ Object.freeze({
    method: "plugin.uninstall",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.installed.list": /* @__PURE__ */ Object.freeze({
    method: "plugin.installed.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.marketplace.add": /* @__PURE__ */ Object.freeze({
    method: "plugin.marketplace.add",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.marketplace.remove": /* @__PURE__ */ Object.freeze({
    method: "plugin.marketplace.remove",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "plugin.app.list": /* @__PURE__ */ Object.freeze({
    method: "plugin.app.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
});
