//! Plugins: the Browse plugins view's wire. Each provider's plugin catalog, what one plugin
//! carries, installing and removing it, the installed list, the marketplaces a person adds, and the
//! apps a plugin carries, per provider account.
//!
//! The provider's own commands change the same installation the terminal uses. The agent and
//! skill lists carry installed items under their read-only plugin origin.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FILE_PATH_MAX_LEN;
use crate::method::methods;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::declaration::ProviderValueText;
use crate::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::HttpsAddress;
use crate::wire::integer::{BoundedInt, SafeInt, count_bound};
use crate::wire::record::Record;
use crate::wire::text::{BoundedText, FreeFormText, NonEmptyText};
use crate::wire::{NullableSchema, True, nullable};

ts_constants! {
    /// The largest page a catalog read can request, also used when the caller omits the limit.
    pub const PLUGIN_CATALOG_PAGE_LIMIT_MAX: usize = 100;
}

/// The number of catalog rows to read, starting at the requested offset.
pub type PluginCatalogLimit = BoundedInt<1, { count_bound(PLUGIN_CATALOG_PAGE_LIMIT_MAX) }>;

/// A token in a provider's own plugin vocabulary: a plugin id, a name, a marketplace.
pub type PluginToken = FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>;

/// Declares a plugin as a list serves it, with the members every such list repeats.
macro_rules! plugin_summary {
    ($(#[doc = $doc:literal])+ $name:ident { $($extra:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub struct $name {
            /// The provider's id for it.
            pub id: PluginToken,
            /// The reviewed installation and the provider's identity for this source.
            pub revision: PluginToken,
            /// Its provider.
            pub provider: ProviderId,
            /// Its name.
            pub name: PluginToken,
            /// The name a person reads.
            pub display_name: NonEmptyText,
            /// Its one-line description.
            pub description: String,
            /// The marketplace it comes from.
            pub marketplace: PluginToken,
            /// Whether the provider reports it installed.
            pub installed: bool,
            /// Whether installing or removing this plugin affects only the signed-in account.
            pub account_scoped: bool,
            /// Whether the installed plugin offers editable options.
            pub has_options: bool,
            /// The provider's reason for being unable to load it.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "NonEmptyText")]
            pub load_error: Option<NonEmptyText>,
            $($extra)*
        }
    };
}

plugin_summary! {
    /// One plugin's names, marketplace and installation state.
    PluginSummary {}
}

/// How many of each kind of item a plugin carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginCarriedCounts {
    /// Agents.
    pub agents: SafeInt<0>,
    /// Skills.
    pub skills: SafeInt<0>,
    /// MCP servers.
    pub mcp_servers: SafeInt<0>,
    /// Hooks.
    pub hooks: SafeInt<0>,
}

/// Where a provider lists the plugin, independently of the marketplace's display name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PluginSection {
    /// The regular catalog.
    Catalog,
    /// Plugins from the person's workspace.
    Workspace,
    /// Plugins shared with the person.
    SharedWithMe,
}

/// A marketplace, including one that currently lists no plugins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginMarketplace {
    /// The reviewed installation and the provider's identity for this source.
    pub revision: PluginToken,
    /// Its provider-assigned name.
    pub name: PluginToken,
    /// Whether the provider allows removing it.
    pub removable: bool,
}

plugin_summary! {
    /// One catalog row: the plugin, and what it carries.
    PluginCatalogEntry {
        /// Where it appears in the provider's catalog.
        pub section: PluginSection,
        /// Counts when available in the catalog. Otherwise, read the items with `plugin.read`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "PluginCarriedCounts")]
        pub carries: Option<PluginCarriedCounts>,
    }
}

/// `plugin.catalog.list` filters the provider's entire catalog before selecting a page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginCatalogListRequest {
    /// The provider.
    pub provider: ProviderId,
    /// Ask for a fresh remote catalog on an explicit refresh of the first page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub force_refetch: Option<True>,
    /// The typed filter.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<0, PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub query: Option<BoundedText<0, PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    /// How many matching plugins to skip. Defaults to zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub offset: Option<SafeInt<0>>,
    /// The maximum number of matching plugins to return.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PluginCatalogLimit")]
    pub limit: Option<PluginCatalogLimit>,
}

/// A page in section order, with counts for positioning an arbitrary page in the filtered list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginCatalogListResponse {
    /// The selected terminal installation for marketplace changes.
    pub terminal: PluginToken,
    /// The page.
    pub plugins: Vec<PluginCatalogEntry>,
    /// The same page range in the provider's matching marketplaces, including empty ones.
    pub marketplaces: Vec<PluginMarketplace>,
    /// Matches across all sections, including those outside this page.
    pub total: SafeInt<0>,
    /// Matches in Workspace, after the regular catalog.
    pub workspace_total: SafeInt<0>,
    /// Matches in Shared with me, after Workspace.
    pub shared_with_me_total: SafeInt<0>,
    /// Matching marketplaces, including those outside this page.
    pub marketplace_total: SafeInt<0>,
    /// Why some marketplaces could not be included.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub warning: Option<NonEmptyText>,
}

/// One plugin, named by its provider and that provider's id for it: what `plugin.read` and
/// `plugin.uninstall` act on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginRef {
    /// The reviewed installation and the provider's identity for this source.
    pub revision: PluginToken,
    /// The provider.
    pub provider: ProviderId,
    /// The provider's id for it.
    pub id: PluginToken,
}

/// A plugin's option values by the option's key, as its provider names them. The daemon saves them
/// through the provider's own verb from its standard input, never on a command line.
pub type PluginOptionValues = Record<PluginToken, ProviderValueText>;

/// `plugin.install`: the plugin to install for the person, with the option values saved before
/// it reaches any session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginInstallRequest {
    /// The reviewed installation and the provider's identity for this source.
    pub revision: PluginToken,
    /// The provider.
    pub provider: ProviderId,
    /// The provider's id for it.
    pub id: PluginToken,
    /// Its option values.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PluginOptionValues")]
    pub options: Option<PluginOptionValues>,
}

/// One option as declared by a plugin. The service never reads back the value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginOption {
    /// The key to use when submitting values.
    pub key: PluginToken,
    /// The field label.
    pub title: NonEmptyText,
    /// The plugin's explanation.
    pub description: String,
    /// Whether to conceal what is typed.
    pub is_sensitive: bool,
    /// Whether the plugin needs an answer.
    pub is_required: bool,
    /// Whether a value is already stored.
    pub is_set: bool,
}

/// Options for an installed plugin, as the provider last read them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginOptionsResponse {
    /// The fields, with which ones have values.
    pub options: Vec<PluginOption>,
}

/// `plugin.options.update`: set only the fields the person supplied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginOptionsUpdateRequest {
    /// The reviewed installation and the provider's identity for this source.
    pub revision: PluginToken,
    /// The provider.
    pub provider: ProviderId,
    /// The provider's plugin id.
    pub id: PluginToken,
    /// The submitted answers, never passed as command-line arguments.
    pub values: PluginOptionValues,
}

/// One item a plugin carries. A driver names a hook by its event in plain words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginItem {
    /// Its name.
    pub name: NonEmptyText,
    /// Its description, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<String>")]
    pub description: Option<String>,
}

/// Every item a plugin carries, by kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginCarriedItems {
    /// Agents.
    pub agents: Vec<PluginItem>,
    /// Skills.
    pub skills: Vec<PluginItem>,
    /// MCP servers.
    pub mcp_servers: Vec<PluginItem>,
    /// Hooks.
    pub hooks: Vec<PluginItem>,
}

/// Where a plugin comes from: its marketplace, and for a plugin fetched from elsewhere, the
/// repository and the commit it was fetched at, always together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|source: &Self, (): &()| {
    if source.repository.is_some() == source.commit.is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(
            "a plugin fetched from a repository names the repository and its commit together",
        ))
    }
}))]
#[schemars(extend("dependentRequired" = { "repository": ["commit"], "commit": ["repository"] }))]
pub struct PluginSource {
    /// Its marketplace.
    pub marketplace: PluginToken,
    /// The repository it was fetched from.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<FILE_PATH_MAX_LEN>")]
    pub repository: Option<FreeFormText<FILE_PATH_MAX_LEN>>,
    /// The commit it was fetched at.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PluginToken")]
    pub commit: Option<PluginToken>,
}

/// What one plugin carries, each item by name and description, and its source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginReadResponse {
    /// What it carries.
    #[garde(skip)]
    pub items: PluginCarriedItems,
    /// Where it comes from.
    #[garde(dive)]
    pub source: PluginSource,
    /// Fields to fill in before installation.
    #[garde(skip)]
    pub options: Vec<PluginOption>,
    /// Whether the app links for this plugin can be read per account.
    #[garde(skip)]
    pub has_apps: bool,
}

/// The installed plugin. An install reaches a live session the way a saved agent does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginInstallResponse {
    /// The plugin.
    pub plugin: PluginSummary,
}

/// A removal's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginUninstallResponse {
    /// Always true.
    pub uninstalled: True,
}

/// `plugin.installed.list`: the installed plugins of one provider, or of every provider when
/// `provider` is absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginInstalledListRequest {
    /// The provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub provider: Option<ProviderId>,
    /// The typed filter.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<0, PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub query: Option<BoundedText<0, PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    /// How many matching plugins to skip. Defaults to zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub offset: Option<SafeInt<0>>,
    /// The maximum number of matching plugins to return.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PluginCatalogLimit")]
    pub limit: Option<PluginCatalogLimit>,
    /// Reuse the current terminal read for paging and filtering an installed-only view.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub reuse: Option<True>,
}

/// The provider's installed plugins, including those installed in the terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginInstalledListResponse {
    /// The selected installation when the caller asked for one provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PluginToken")]
    pub terminal: Option<PluginToken>,
    /// The plugins.
    pub plugins: Vec<PluginSummary>,
    /// Matching installations before paging.
    pub total: SafeInt<0>,
}

/// The two ways a person can name a marketplace. Only the folder goes through the chooser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PluginMarketplaceSource {
    /// A repository address in the provider's notation.
    Repository {
        /// The address as entered.
        address: FreeFormText<FILE_PATH_MAX_LEN>,
    },
    /// A local marketplace.
    Folder {
        /// The path main puts in place of the chooser token.
        folder_path: FreeFormText<FILE_PATH_MAX_LEN>,
    },
}

/// `plugin.marketplace.add`: adds a marketplace by a repository address or a folder, through the
/// provider's own command. A folder is picked with the platform's own chooser; the desktop main
/// process puts its path in place of the chooser's token. Each provider's official marketplace is
/// there without adding it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginMarketplaceAddRequest {
    /// The selected terminal installation for marketplace changes.
    pub terminal: PluginToken,
    /// The provider.
    pub provider: ProviderId,
    /// The repository address or folder.
    pub source: PluginMarketplaceSource,
}

/// The name the provider gave the added marketplace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginMarketplaceAddResponse {
    /// The marketplace's name.
    pub name: PluginToken,
}

/// `plugin.marketplace.remove`: removes a marketplace by the name its provider gave it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginMarketplaceRemoveRequest {
    /// The reviewed installation and the provider's identity for this source.
    pub revision: PluginToken,
    /// The provider.
    pub provider: ProviderId,
    /// The marketplace's name.
    pub name: PluginToken,
}

/// A marketplace removal's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginMarketplaceRemoveResponse {
    /// Always true.
    pub removed: True,
}

/// `plugin.app.list`: a plugin's apps, on a provider whose plugins carry them. An app is a tool
/// server its provider hosts, reached through a provider account's sign-in, so its link is kept
/// per account and every linked app reaches every session on that account without loading
/// anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginAppListRequest {
    /// The reviewed installation and the provider's identity for this source.
    pub revision: PluginToken,
    /// The provider, one whose plugins carry apps.
    pub provider: ProviderId,
    /// The plugin.
    pub plugin_id: PluginToken,
    /// Ask the provider to refresh account links when the user returns from the browser.
    pub force_refetch: bool,
}

/// One provider account's link to an app. `connectUrl` is the app's page on the provider's site,
/// where the person links it while signed in as that account; the view opens it in the browser and
/// reads the list again when the window regains focus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginAppAccountLink {
    /// The account.
    pub provider_account_id: ProviderAccountId,
    /// The account label to show when there is more than one.
    pub name: NonEmptyText,
    /// Whether the app is linked on it.
    pub linked: bool,
    /// The app's page on the provider's site.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HttpsAddress<{ usize::MAX }>")]
    pub connect_url: Option<HttpsAddress<{ usize::MAX }>>,
    /// Why this account cannot link an app, in the provider's words.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub unavailable: Option<NonEmptyText>,
}

/// One app a plugin carries, and its link on each account of its provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginApp {
    /// The app.
    pub app_id: PluginToken,
    /// Its name.
    pub name: NonEmptyText,
    /// Its link on each account.
    pub accounts: Vec<PluginAppAccountLink>,
}

/// The plugin's apps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PluginAppListResponse {
    /// The apps.
    pub apps: Vec<PluginApp>,
}

methods! {
    /// The `plugin.*` methods.
    pub const PLUGIN_METHOD_DESCRIPTORS = [
        /// One provider's catalog, filtered.
        PluginCatalogList = query "plugin.catalog.list" {
            mutating: false,
            params: PluginCatalogListRequest,
            result: PluginCatalogListResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// What one plugin carries.
        PluginRead = query "plugin.read" {
            mutating: false,
            params: PluginRef,
            result: PluginReadResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// Reads the installed plugin's options without their values.
        PluginOptionsRead = query "plugin.options.read" {
            mutating: false,
            params: PluginRef,
            result: PluginOptionsResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// Changes an installed plugin's options.
        PluginOptionsUpdate = mutation "plugin.options.update" {
            mutating: true,
            params: PluginOptionsUpdateRequest,
            result: PluginOptionsResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// Installs a plugin for the person.
        PluginInstall = mutation "plugin.install" {
            mutating: true,
            params: PluginInstallRequest,
            result: PluginInstallResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// Removes a plugin.
        PluginUninstall = mutation "plugin.uninstall" {
            mutating: true,
            params: PluginRef,
            result: PluginUninstallResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// The installed plugins.
        PluginInstalledList = query "plugin.installed.list" {
            mutating: false,
            params: PluginInstalledListRequest,
            result: PluginInstalledListResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// Adds a marketplace.
        PluginMarketplaceAdd = mutation "plugin.marketplace.add" {
            mutating: true,
            params: PluginMarketplaceAddRequest,
            result: PluginMarketplaceAddResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// Removes a marketplace.
        PluginMarketplaceRemove = mutation "plugin.marketplace.remove" {
            mutating: true,
            params: PluginMarketplaceRemoveRequest,
            result: PluginMarketplaceRemoveResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
        /// A plugin's apps.
        PluginAppList = query "plugin.app.list" {
            mutating: false,
            params: PluginAppListRequest,
            result: PluginAppListResponse,
            refusals: [ProviderNotFound, ProviderCapabilityUnsupported, ProviderUnavailable],
        },
    ];
}

/// The TypeScript module of the plugins view.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "plugin",
    doc: "Plugins: each provider's catalog, what one plugin carries, installing and removing it, \
          the installed list, marketplaces, and a plugin's apps per provider account.",
    definitions: &[
        Definition::read::<PluginSummary>(),
        Definition::read::<PluginCarriedCounts>(),
        Definition::read::<PluginSection>(),
        Definition::read::<PluginMarketplace>(),
        Definition::read::<PluginCatalogEntry>(),
        Definition::read::<PluginCatalogListRequest>(),
        Definition::read::<PluginCatalogListResponse>(),
        Definition::read::<PluginRef>(),
        Definition::read::<PluginInstallRequest>(),
        Definition::read::<PluginOption>(),
        Definition::read::<PluginOptionsResponse>(),
        Definition::read::<PluginOptionsUpdateRequest>(),
        Definition::read::<PluginItem>(),
        Definition::read::<PluginCarriedItems>(),
        Definition::read::<PluginSource>(),
        Definition::read::<PluginReadResponse>(),
        Definition::read::<PluginInstallResponse>(),
        Definition::read::<PluginUninstallResponse>(),
        Definition::read::<PluginInstalledListRequest>(),
        Definition::read::<PluginInstalledListResponse>(),
        Definition::read::<PluginMarketplaceSource>(),
        Definition::read::<PluginMarketplaceAddRequest>(),
        Definition::read::<PluginMarketplaceAddResponse>(),
        Definition::read::<PluginMarketplaceRemoveRequest>(),
        Definition::read::<PluginMarketplaceRemoveResponse>(),
        Definition::read::<PluginAppListRequest>(),
        Definition::read::<PluginAppAccountLink>(),
        Definition::read::<PluginApp>(),
        Definition::read::<PluginAppListResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PLUGIN_METHOD_DESCRIPTORS],
};
