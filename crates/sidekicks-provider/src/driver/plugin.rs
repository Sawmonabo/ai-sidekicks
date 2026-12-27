//! Provider-owned plugin installation and discovery. Only the provider knows its catalog,
//! installation paths, connection state and how changes reach an account.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginCarriedCounts, PluginCarriedItems,
    PluginCatalogEntry, PluginInstallRequest, PluginMarketplace, PluginMarketplaceSource,
    PluginOptionValues, PluginOptionsResponse, PluginReadResponse, PluginRef, PluginSection,
    PluginSource, PluginSummary, PluginToken,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_ipc::domain_error::DomainError;
use url::Url;

use super::contract::error::{DriverError, read_provider_words};
use crate::account::registry::RegisteredAccount;
use crate::wsl::GuestHome;

pub mod inventory;

/// Release catalog summaries and the provider's browsing resources after this much inactivity.
pub const PLUGIN_BROWSE_IDLE: Duration = Duration::from_secs(60);

/// The installation that supplied a list. Account-local plugins also depend on the active
/// terminal sign-in. No private paths or account details leave the provider.
#[derive(Clone, PartialEq, Eq)]
pub struct PluginTarget {
    /// Terminal settings and the selected place and home.
    pub terminal: PluginToken,
    /// The active identity for account-scoped plugins, when available.
    pub account: Option<PluginToken>,
}

/// Bind a reviewed row to provider-owned evidence. Use a daemon-local key to keep
/// paths, configuration revisions and account names private even on a small input space.
pub fn plugin_revision(evidence: impl serde::Serialize) -> Result<PluginToken, DriverError> {
    static KEY: std::sync::LazyLock<Result<[u8; 32], getrandom::Error>> =
        std::sync::LazyLock::new(|| {
            let mut bytes = [0_u8; 32];
            getrandom::fill(&mut bytes)?;
            Ok(bytes)
        });
    let key = KEY
        .as_ref()
        .map_err(|_| plugin_failure("Couldn't identify the plugin installation."))?;
    let mut hash = blake3::Hasher::new_keyed(key);
    serde_json::to_writer(&mut hash, &evidence)
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    token(hash.finalize().to_hex().as_str())
}

/// Refuse to apply a confirmation to a replacement installation, account or source.
pub fn require_revision(reviewed: &PluginToken, current: &PluginToken) -> Result<(), DriverError> {
    if reviewed != current {
        return Err(plugin_failure(
            "The plugin or its installation changed. Refresh the catalog and try again.",
        ));
    }
    Ok(())
}

/// The complete provider listing, before the daemon filters it into pages.
pub struct PluginListing {
    /// The installation that supplied these rows.
    pub target: PluginTarget,
    /// A provider failure that left a partial catalog usable.
    pub warning: Option<NonEmptyText>,
    /// Plugin summaries in provider order.
    pub plugins: Vec<PluginCatalogEntry>,
    /// All marketplaces, including those without plugins.
    pub marketplaces: Vec<PluginMarketplace>,
}

/// Files reported by a provider for one enabled installation. Paths belong to the provider.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginRoot {
    /// The provider's plugin id.
    pub id: PluginToken,
    /// The owning provider.
    pub provider: ProviderId,
    /// The name used as a namespace on skills and agents.
    pub name: NonEmptyText,
    /// The plugin's installation folder.
    pub folder: PathBuf,
    /// Absolute paths of the individual skill folders.
    pub skills: Vec<PathBuf>,
    /// Absolute paths of the agent files.
    pub agents: Vec<PathBuf>,
}

/// A single read of the installation, including disabled or unloadable items in the list.
pub struct InstalledPlugins {
    /// The installation that supplied these rows.
    pub target: PluginTarget,
    /// All installed plugins.
    pub plugins: Vec<PluginSummary>,
    /// The installations contributing files to the libraries.
    pub roots: Vec<PluginRoot>,
}

/// Which installation to read and whether the browser will ask for other rows on it.
pub enum PluginInventory {
    /// The person's catalog, including plugins no longer available for installation.
    Browser(Option<Arc<GuestHome>>),
    /// A native or distribution installation watched by the libraries.
    Watched(Option<Arc<GuestHome>>),
}

impl PluginInventory {
    /// The distribution whose terminal folders supply this list, if any.
    pub fn guest(&self) -> Option<&Arc<GuestHome>> {
        match self {
            Self::Browser(guest) | Self::Watched(guest) => guest.as_ref(),
        }
    }
}

/// Access to a driver's optional marketplace and installed plugins.
pub trait ProviderPluginAccess {
    /// The provider's marketplace and installed plugin operations.
    fn plugins(&self) -> Option<&dyn ProviderPlugins> {
        None
    }
}

impl<T: ProviderPlugins> ProviderPluginAccess for T {
    fn plugins(&self) -> Option<&dyn ProviderPlugins> {
        Some(self)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ProviderPluginAccess for super::contract::MockProviderDriver {}

/// Provider actions carried out for one installation, serialized with its file watcher.
pub trait ProviderPlugins: Send + Sync {
    /// Files whose changes require an installed-list refresh.
    fn watch_paths(&self, guest: Option<&GuestHome>) -> Vec<PathBuf>;

    /// The settings and installed revisions that affect loading. Ignore unrelated writes.
    fn revision(
        &self,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<Option<u64>, DriverError>>;

    /// Follow changes to a native login that selects the watched paths.
    fn watch_login(&self) -> Option<sidekicks_platforms::LoginEnvironment> {
        None
    }

    /// Apply settings that share these files when no inventory refresh will
    /// deliver them. This path can only update already running services.
    fn watched_settings(&self, _guest: Option<Arc<GuestHome>>) -> Option<BoxFuture<'_, ()>> {
        None
    }

    /// The distribution serving this browser when the native installation is unavailable.
    fn browser_guest(&self) -> BoxFuture<'_, Result<Option<Arc<GuestHome>>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    /// Reads the catalog, requesting a fresh remote copy only on explicit refresh.
    fn catalog(&self, force_refetch: bool) -> BoxFuture<'_, Result<PluginListing, DriverError>>;

    /// Reads only the installed list. Never fetches the full remote catalog.
    fn installed(
        &self,
        inventory: PluginInventory,
    ) -> BoxFuture<'_, Result<InstalledPlugins, DriverError>>;

    /// Resolves an id against the provider's list before inspecting its contents.
    fn read(&self, plugin: PluginRef) -> BoxFuture<'_, Result<PluginReadResponse, DriverError>>;

    /// Saves optional answers on installation before publishing the new plugin.
    fn install(
        &self,
        request: PluginInstallRequest,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Removes an installation through its provider.
    fn uninstall(
        &self,
        plugin: PluginRef,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Adds a remote repository or a folder chosen by the host, returning its assigned name.
    fn add_marketplace(
        &self,
        source: String,
        terminal: PluginToken,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<PluginToken, DriverError>>;

    /// Removes a named marketplace.
    fn remove_marketplace(
        &self,
        name: PluginToken,
        revision: PluginToken,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Saves supplied fields only and reads back their presence, never the stored values.
    fn options(
        &self,
        plugin: PluginRef,
        guest: Option<Arc<GuestHome>>,
        values: Option<PluginOptionValues>,
    ) -> BoxFuture<'_, Result<PluginOptionsResponse, DriverError>>;

    /// Reads connection status separately for each account.
    fn apps(
        &self,
        request: PluginAppListRequest,
        accounts: Vec<RegisteredAccount>,
    ) -> BoxFuture<'_, Result<PluginAppListResponse, DriverError>>;

    /// Follows the terminal installation in each account home.
    fn refresh(
        &self,
        accounts: Vec<RegisteredAccount>,
        configured: Option<(PluginToken, PluginOptionValues)>,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;
}

/// A provider's own scrubbed failure for the plugin browser.
pub fn plugin_failure(detail: &str) -> DriverError {
    let mut refusal = DomainError::new(
        "The provider could not complete this plugin request.",
        RefusalCode::ProviderUnavailable,
    );
    if let Some(words) = read_provider_words(detail) {
        refusal = refusal.with_detail(json!({ "providerFailureDetail": words }));
    }
    refusal.into()
}

fn repository_url(url: &Url) -> bool {
    url.host_str().is_some() && matches!(url.scheme(), "http" | "https" | "ssh" | "git" | "git+ssh")
}

/// A managed installation needs the original address. Reject a private URL
/// instead of substituting the redacted spelling intended for display.
pub fn transferable_plugin_source(address: &str) -> bool {
    if Path::new(address).is_absolute() {
        return true;
    }
    let clean = |text: &str| sidekicks_ipc::redaction::scrub_credentials(text) == text;
    if address.contains("://") {
        let Ok(mut url) = Url::parse(address) else {
            return false;
        };
        if !repository_url(&url) || url.password().is_some() || url.query().is_some() {
            return false;
        }
        if matches!(url.scheme(), "ssh" | "git+ssh")
            && url.username() == "git"
            && url.set_username("").is_err()
        {
            return false;
        }
        return url.username().is_empty() && clean(url.as_str());
    }
    // Git's SCP spelling may name its standard transport user.
    !address.contains('?')
        && clean(address)
        && address
            .split_once(':')
            .is_none_or(|(host, _)| !host.contains('@') || host.starts_with("git@"))
}

/// The visible source of a plugin. Strip any Git credentials and signed query before display.
pub fn plugin_source(
    marketplace: &str,
    repository: Option<&str>,
    commit: Option<&str>,
) -> Result<PluginSource, DriverError> {
    let mut source = PluginSource {
        marketplace: token(marketplace)?,
        repository: None,
        commit: None,
    };
    let (Some(address), Some(revision)) = (repository, commit) else {
        return Ok(source);
    };
    let address = if let Ok(mut url) = Url::parse(address) {
        if !repository_url(&url) {
            return Ok(source);
        }
        if url.set_username("").is_err() || url.set_password(None).is_err() {
            return Ok(source);
        }
        url.set_query(None);
        url.set_fragment(None);
        url.to_string()
    } else {
        address
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    if let Ok(repository) = FreeFormText::new(sidekicks_ipc::redaction::scrub_credentials(&address))
    {
        source.repository = Some(repository);
        source.commit = Some(token(revision)?);
    }
    Ok(source)
}

/// A provider id, marketplace or plugin name that fits the wire.
pub fn token(text: &str) -> Result<PluginToken, DriverError> {
    PluginToken::new(text.to_owned())
        .map_err(|_invalid_name| plugin_failure("The provider returned an invalid plugin name."))
}

/// The summary and any counts available without a separate detail request.
pub fn catalog_entry(
    summary: PluginSummary,
    section: PluginSection,
    items: Option<&PluginCarriedItems>,
) -> PluginCatalogEntry {
    let count = |length: usize| SafeInt::new(length as u64).expect("plugin replies are bounded");
    PluginCatalogEntry {
        id: summary.id,
        revision: summary.revision,
        name: summary.name,
        provider: summary.provider,
        marketplace: summary.marketplace,
        description: summary.description,
        display_name: summary.display_name,
        installed: summary.installed,
        account_scoped: summary.account_scoped,
        has_options: summary.has_options,
        load_error: summary.load_error,
        section,
        carries: items.map(|items| PluginCarriedCounts {
            agents: count(items.agents.len()),
            skills: count(items.skills.len()),
            mcp_servers: count(items.mcp_servers.len()),
            hooks: count(items.hooks.len()),
        }),
    }
}

/// Only the folder arm can name a local path. Repository shorthand expands to a network
/// address so even an existing relative folder with that name cannot be installed.
pub fn marketplace_source(source: PluginMarketplaceSource) -> Result<String, DriverError> {
    let invalid = || plugin_failure("Enter a repository address or choose a folder.");
    let address = match source {
        PluginMarketplaceSource::Folder { folder_path } => {
            return Path::new(folder_path.as_str())
                .is_absolute()
                .then(|| folder_path.into_string())
                .ok_or_else(invalid);
        }
        PluginMarketplaceSource::Repository { address } => address.into_string(),
    };
    if address.starts_with('-') || address.contains(['\\', '\r', '\n']) || address.trim() != address
    {
        return Err(invalid());
    }
    if address.contains("://") {
        return Url::parse(&address)
            .ok()
            .filter(|url| repository_url(url) && !url.path().trim_matches('/').is_empty())
            .map(|_| address)
            .ok_or_else(invalid);
    }
    if let Some((host, path)) = address.split_once(':') {
        if host.contains('/') || host.chars().any(char::is_whitespace) {
            return Err(invalid());
        }
        let host = host.rsplit_once('@').map_or(host, |(_, name)| name);
        if host.len() > 1
            && !path.is_empty()
            && !path.starts_with(':')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            && !matches!(host, "." | "..")
            && !host.eq_ignore_ascii_case("file")
        {
            return Ok(address);
        }
        return Err(invalid());
    }
    let (base, reference) = address
        .split_once('#')
        .or_else(|| address.rsplit_once('@'))
        .unwrap_or((&address, ""));
    let (owner, repo) = base.split_once('/').ok_or_else(invalid)?;
    let component = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !component(owner) || !component(repo) || reference.starts_with('-') {
        return Err(invalid());
    }
    let suffix = if repo
        .rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("git"))
    {
        ""
    } else {
        ".git"
    };
    let revision = if reference.is_empty() {
        String::new()
    } else {
        format!("#{reference}")
    };
    Ok(format!("https://github.com/{base}{suffix}{revision}"))
}
