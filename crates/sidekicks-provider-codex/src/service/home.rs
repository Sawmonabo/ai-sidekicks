//! Each Codex supervisor owns or joins a service on one home. Account and switching
//! services can outlive the daemon. Capability probes and key checks each hold a
//! transient service on a private home. Terminal clients use the person's own folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_platforms::{LoginEnvironment, PathRules};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_provider::driver::session_inspector::InspectedSession;
use sidekicks_provider::driver::{ProviderAccountFolders, ProviderAccountReader};
use sidekicks_std::port_registration::PortRegistration;

use crate::DESCRIPTOR;
use crate::service::registry::CodexHomeResolver;

/// The key of a binding's recovery data that names the home holding its conversation.
const CONVERSATION_HOME_KEY: &str = "conversationHome";

/// The value of [`CONVERSATION_HOME_KEY`] for a conversation the switching home holds.
const SWITCHING_CONVERSATION_HOME: &str = "switching";

/// What a Codex home is to the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CodexHomeKind {
    /// The home the app manages for the account it names.
    Account(ProviderAccountId),
    /// The home the app manages for an account signed in with a pasted API key; its service keeps
    /// the key it is handed in memory alone.
    ApiKeyAccount(ProviderAccountId),
    /// The daemon's own home under its data folder, apart from every account home, where the one
    /// switching service runs on tokens the daemon hands it, carrying every session that follows
    /// the provider's current account; it keeps no sign-in of its own.
    Switching,
    /// The person's own Codex folder, which the daemon runs a service on only while terminal reach
    /// is on.
    PersonalFolder,
    /// An empty folder of the daemon's own that the capability read runs one short-lived service
    /// in, signed in to no account.
    CapabilityRead,
    /// A folder of the daemon's own, made for one MCP server's sign-in through Codex's own client
    /// and deleted after it, holding only that server's entry and the sign-in Codex saves.
    McpSignIn,
    /// A folder of the daemon's own that one status read of a pasted API key runs one short-lived
    /// service in.
    TokenStatusRead,
    /// A kept home opened only to purge a conversation, with no account or stored sign-in.
    RemovedAccount,
}

/// The Codex home one service runs on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CodexServiceHome {
    /// The home, absolute.
    pub(crate) codex_home: PathBuf,
    /// What the home is to the daemon.
    pub(crate) kind: CodexHomeKind,
}

/// Which home holds a conversation, kept in its binding's recovery data, so its resume and its
/// purge reach the service that holds it whichever account it ran on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexConversationHome {
    /// The home of the account the binding names, which recovery data with no home member means.
    Account,
    /// The switching home.
    Switching,
}

/// Which kind of service a supervisor holds, which decides how it starts, how its end is read and
/// who may stop it. A session's recovery and a conversation's purge read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexServiceKind {
    /// The daemon's own service with no hook switch. An account or switching home keeps a
    /// lasting service in its record across daemon restarts. An MCP sign-in runs a child
    /// only for that sign-in.
    Account,
    /// A child on its own socket for reads and account operations outside sessions. Readers
    /// can share one on an account or personal folder. Capability probes and pasted key checks
    /// each hold a private home. The last holder stops the child.
    Transient,
    /// The lasting service on the person's own Codex folder that terminals join: started by the
    /// daemon in a session of its own with the daemon's two hooks, kept in its record, outliving a
    /// daemon restart.
    Terminal,
    /// A service on the person's own Codex folder that is not the daemon's: Codex's own managed
    /// daemon while it is in use, or a lasting service answering on the socket whose record this
    /// daemon cannot pin (an inference: a live service the daemon cannot pin is never signaled).
    /// The daemon only connects to it and never stops it.
    Joined,
}

/// The homes the driver's services run on: an account the app manages runs in its own folder, and
/// the person's own Codex folder is terminal reach's alone.
pub(crate) struct CodexHomes {
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    base_environment: LoginEnvironment,
    home_folder: PathBuf,
}

/// The native login follows each capture. A distribution has its own selected login.
#[derive(Clone)]
pub(crate) enum PersonalHome {
    /// The same resolver terminal reach uses.
    Native(Arc<CodexHomes>),
    /// The host path selected together with the service's environment.
    Selected(PathBuf),
}

impl PersonalHome {
    /// The native base for a tilde path. Selected guest settings resolve on their own disk.
    pub(crate) fn native_home(&self) -> Option<&Path> {
        match self {
            Self::Native(homes) => Some(&homes.home_folder),
            Self::Selected(_) => None,
        }
    }

    /// The person's current Codex folder as seen by the daemon.
    pub(crate) fn current(&self) -> PathBuf {
        match self {
            Self::Native(homes) => homes.terminal_reach_home().codex_home,
            Self::Selected(folder) => folder.clone(),
        }
    }

    /// Only a native service can follow the host's login changes.
    pub(super) fn login(&self) -> Option<LoginEnvironment> {
        match self {
            Self::Native(homes) => Some(homes.base_environment.clone()),
            Self::Selected(_) => None,
        }
    }
}

impl CodexServiceHome {
    /// The account the home belongs to; `None` for the switching home, the person's own folder
    /// and the folders the capability read, an MCP sign-in and a pasted key's status read run in.
    pub(crate) fn provider_account_id(&self) -> Option<&ProviderAccountId> {
        match &self.kind {
            CodexHomeKind::Account(provider_account_id)
            | CodexHomeKind::ApiKeyAccount(provider_account_id) => Some(provider_account_id),
            CodexHomeKind::Switching
            | CodexHomeKind::PersonalFolder
            | CodexHomeKind::CapabilityRead
            | CodexHomeKind::McpSignIn
            | CodexHomeKind::RemovedAccount
            | CodexHomeKind::TokenStatusRead => None,
        }
    }
}

impl CodexConversationHome {
    /// The home a conversation on a service of `home` lives in.
    pub(crate) fn of_service(home: &CodexServiceHome) -> Self {
        match home.kind {
            CodexHomeKind::Switching => Self::Switching,
            CodexHomeKind::Account(_)
            | CodexHomeKind::ApiKeyAccount(_)
            | CodexHomeKind::PersonalFolder
            | CodexHomeKind::CapabilityRead
            | CodexHomeKind::McpSignIn
            | CodexHomeKind::RemovedAccount
            | CodexHomeKind::TokenStatusRead => Self::Account,
        }
    }

    /// The home a session pinned as `account_pin` opens a conversation in: a session following
    /// the current account runs on the switching home, which moves it with each switch; a pinned
    /// one on its account's own.
    pub(crate) fn for_pin(account_pin: SessionAccountPin) -> Self {
        match account_pin {
            SessionAccountPin::FollowsCurrent => Self::Switching,
            SessionAccountPin::Pinned => Self::Account,
        }
    }

    /// Refuse malformed recovery data before selecting a stored thread's service.
    /// Only an absent marker identifies an isolated account's home.
    pub(crate) fn checked(runtime_metadata: &Map<String, Value>) -> Result<Self, DriverError> {
        match runtime_metadata.get(CONVERSATION_HOME_KEY) {
            None => Ok(Self::Account),
            Some(Value::String(home)) if home == SWITCHING_CONVERSATION_HOME => Ok(Self::Switching),
            Some(_) => Err(DriverError::Internal(
                "The saved Codex conversation home is invalid".into(),
            )),
        }
    }

    /// The home holding an inspected `session`'s conversation while no live view shows it: the
    /// one its latest binding's recovery data names, else the one its account pin picks.
    pub(crate) fn of_inspected(session: &InspectedSession) -> Result<Self, DriverError> {
        Self::for_session(session.account_pin, session.runtime_metadata.as_ref())
    }

    /// A stored thread remains on its original home regardless of the current account pin.
    pub(crate) fn for_session(
        pin: SessionAccountPin,
        metadata: Option<&Map<String, Value>>,
    ) -> Result<Self, DriverError> {
        metadata.map_or_else(|| Ok(Self::for_pin(pin)), Self::checked)
    }

    /// Writes the home into recovery data `runtime_metadata`: the switching home by name, the
    /// account's by leaving the member out.
    pub(crate) fn keep_in(self, runtime_metadata: &mut Map<String, Value>) {
        match self {
            Self::Account => {
                runtime_metadata.remove(CONVERSATION_HOME_KEY);
            }
            Self::Switching => {
                runtime_metadata.insert(
                    CONVERSATION_HOME_KEY.to_owned(),
                    Value::from(SWITCHING_CONVERSATION_HOME),
                );
            }
        }
    }
}

impl CodexServiceKind {
    /// Whether the daemon started the process and so reads its end as its own: a crash it
    /// restarts, or, for a transient service, a plain stop.
    pub(crate) const fn is_daemons_own(self) -> bool {
        match self {
            Self::Account | Self::Transient | Self::Terminal => true,
            Self::Joined => false,
        }
    }

    /// Whether a service of this kind starts with Codex's own browser tool off: the daemon's own
    /// service, whose sessions browse through the daemon's browser tools; never the terminal
    /// service on the person's own Codex folder, whose terminals keep what the person chose, nor
    /// one the daemon only joins.
    pub(crate) const fn is_codex_browser_off(self) -> bool {
        match self {
            Self::Account | Self::Transient => true,
            Self::Terminal | Self::Joined => false,
        }
    }
}

impl CodexHomes {
    /// The homes resolved through `provider_accounts`, the person's own folder named by
    /// `base_environment`'s `CODEX_HOME`, else `.codex` under `home_folder`.
    pub(crate) fn new(
        provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
        base_environment: LoginEnvironment,
        home_folder: &Path,
    ) -> Self {
        Self {
            provider_accounts,
            base_environment,
            home_folder: home_folder.to_owned(),
        }
    }
}

impl CodexHomeResolver for CodexHomes {
    fn codex_home_for<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
    ) -> BoxFuture<'call, Result<(ProviderAccountFolders, CodexHomeKind), DriverError>> {
        resolve_codex_account_folders(&self.provider_accounts, provider_account_id).boxed()
    }

    fn terminal_folder(&self) -> (CodexServiceHome, bool) {
        let (codex_home, default) = personal_home(
            &self.base_environment.snapshot(),
            &self.home_folder,
            PathRules::NATIVE,
        );
        (
            CodexServiceHome {
                codex_home,
                kind: CodexHomeKind::PersonalFolder,
            },
            default,
        )
    }
}

/// Resolve the registered directories and login kind together. Credential operations
/// keep this selection through use, rejecting a missing or replaced directory.
pub(crate) async fn resolve_codex_account_folders(
    provider_accounts: &PortRegistration<Arc<dyn ProviderAccountReader>>,
    provider_account_id: &ProviderAccountId,
) -> Result<(ProviderAccountFolders, CodexHomeKind), DriverError> {
    let accounts = provider_accounts
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let folders = accounts
        .resolve_account_folders(provider_account_id.clone())
        .await?;
    let mode = accounts
        .read_observed_auth_mode(provider_account_id.clone())
        .await
        .map_err(DriverError::Internal)?;
    Ok((
        folders,
        codex_account_home_kind(provider_account_id.clone(), mode),
    ))
}

/// The kind of the home the app manages for `provider_account_id`'s account, which signs in as
/// `mode` reads: the API-key kind for a pasted key, else the plain account kind.
pub(crate) fn codex_account_home_kind(
    provider_account_id: ProviderAccountId,
    mode: Option<ProviderAuthMode>,
) -> CodexHomeKind {
    if mode == Some(ProviderAuthMode::ApiKey) {
        CodexHomeKind::ApiKeyAccount(provider_account_id)
    } else {
        CodexHomeKind::Account(provider_account_id)
    }
}

/// Resolve the person's Codex folder by the login shell's rules. Only the default
/// folder under the user's home may be created for terminal reach.
pub(crate) fn personal_home(
    environment: &[(String, String)],
    home: &Path,
    rules: PathRules,
) -> (PathBuf, bool) {
    const DEFAULT_FOLDER: &str = ".codex";
    let named = DESCRIPTOR
        .credential_home_environment_names
        .iter()
        .find_map(|name| {
            rules
                .environment_value(environment, name)
                .filter(|value| !value.is_empty())
        });
    if let Some(value) = named {
        return (PathBuf::from(value), false);
    }
    // The host and distribution must produce the same Linux spelling. A native
    // directory whose name is not UTF-8 keeps its original bytes.
    let folder = if let (PathRules::Posix, Some(home)) = (rules, home.to_str()) {
        PathBuf::from(rules.join(home, DEFAULT_FOLDER))
    } else {
        home.join(DEFAULT_FOLDER)
    };
    (folder, true)
}
