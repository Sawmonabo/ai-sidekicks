//! The server an MCP sign-in reaches, read from its binding: the provider's declaration, the whole
//! address the binding's entry declares as its driver reads it, never the stripped one the
//! inventory serves, the client the server's owner issued with the secret its driver reads for it,
//! held only in memory, the scopes and the resource the entry asks for, the `https:` address its
//! authorization server's metadata is read at where the entry names one, the binding's project
//! root on this computer, the environment rows that fill the address's variables and each
//! provider's current account.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use oauth2::TokenResponse as _;
use reqwest::Url;
use secrecy::SecretString;
use sidekicks_contracts::dpop::DPOP_AUTHORIZATION_SCHEME;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::mcp::governance::McpServerSignInUnsupportedReason;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::config::{McpServerAddress, McpServerConfigView};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInCallback, RedirectAddress,
};
use sidekicks_provider::driver::mcp_server::read::{McpServerDeclaration, McpServerSignInSettings};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountReader};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::project::records::{AttachedProjectRoot, ProjectRecords};

use crate::binding::resolver::{McpBindingRow, attached_root_path, detached_root_path};
use crate::binding::store::McpBindingKey;
use crate::binding::{declared_root, root_folder};
use crate::errors::McpRefusal;
use crate::inventory_service::McpInventoryService;
use crate::sign_in::credential_store::{SignInCustody, SignInCustodyError};
use crate::sign_in::service::{
    AddressedServer, OwnerIssuedClient, ProviderAccounts, SignInServer, SignInTarget,
};

/// What a sign-in's target is read from: the inventory's declarations, the providers' drivers,
/// whose reads give the whole address, the provider accounts, and the machine's settings and the
/// projects, whose environment rows fill the address's variables.
pub struct SignInTargetReads {
    pub(super) inventory: Arc<McpInventoryService>,
    providers: Arc<ProviderRegistry>,
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    machine_settings: Arc<dyn MachineSettingsReader>,
    projects: Arc<ProjectRecords>,
}

/// Reads again the secret of the client a server's owner issued, where the provider of the binding
/// whose entry names it keeps it, for a renewal or a revocation of a sign-in made as that client,
/// so a rotated secret is sent and none is kept beyond the call.
pub trait OwnerClientSecretReads: Send + Sync {
    /// The secret `binding`'s entry gives its owner's client now; `None` where it gives none.
    /// Fails as the binding's provider, its environment rows, the accounts or the driver's read
    /// fail, an entry that is gone among them.
    fn read_owner_client_secret<'read>(
        &'read self,
        binding: &'read McpServerBindingRef,
    ) -> BoxFuture<'read, Result<Option<SecretString>, HandlerError>>;
}

/// A sign-in's target as read: the target, the scopes its entry asks for and the account each
/// provider's flow runs for.
pub(crate) struct SignInTargetRead {
    /// The binding and how its server is reached.
    pub(crate) target: SignInTarget,
    /// The driver retains the sign-in in this provider account.
    pub(super) is_native: bool,
    /// The scopes the entry asks for; none where it names none.
    pub(crate) scopes: Vec<String>,
    /// Each provider's current account; a provider with none offers no flow.
    pub(crate) provider_accounts: ProviderAccounts,
}

/// What the bindings' environment rows are read from, read once for any number of bindings: the
/// machine's `Every project` rows, the attached roots and each project's rows once read.
struct EnvironmentRowReads {
    every_project_rows: Vec<EnvironmentRow>,
    attached_roots: Vec<AttachedProjectRoot>,
    project_rows: HashMap<ProjectId, Vec<EnvironmentRow>>,
}

/// An owner's callback cannot be used with the declared client.
struct OwnerCallbackUnparsed;

impl SignInTargetReads {
    /// The reads over `inventory`, the drivers of `providers`, the accounts reader
    /// `provider_accounts` holds, the settings `machine_settings` reads and the `projects`.
    pub fn new(
        inventory: Arc<McpInventoryService>,
        providers: Arc<ProviderRegistry>,
        provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
        machine_settings: Arc<dyn MachineSettingsReader>,
        projects: Arc<ProjectRecords>,
    ) -> Self {
        Self {
            inventory,
            providers,
            provider_accounts,
            machine_settings,
            projects,
        }
    }

    /// The target of a sign-in to `binding`, its whole address, the callback the provider's own
    /// client sends and the secret of a client its owner issued read through the provider's driver
    /// in one read of the server's entry, made only once the metadata address passes. Refuses, in
    /// this order: for a binding no provider lists, a connector included,
    /// `mcp.server.configUnreadable` where the config that may declare it could not be read and
    /// `mcp.server.notFound` otherwise; `mcp.server.signInUnsupported` for a metadata address its
    /// sign-in settings name that does not parse (`metadataAddressUnreadable`) or is no `https:`
    /// address (`metadataAddressNotHttps`), before every other check, any secret read or helper
    /// run; then `mcp.server.signInUnsupported` for a connector, whose sign-in is its account's own
    /// (`notReachedAtAddress`), for a WebSocket server and a server whose declared address does not
    /// read (`addressUnreadable`) and for an owner's callback that is no address
    /// (`ownerCallbackUnserved`). Answers an inventory or driver failure, a secret or a callback
    /// that does not read among them, as each answers a call, and an accounts, settings or project
    /// read that fails, or a stored project root that is no path, as a fault.
    pub(crate) async fn read(
        &self,
        binding: &McpServerBindingRef,
        client_idempotency_key: ClientUuid,
    ) -> Result<SignInTargetRead, HandlerError> {
        let unsupported = |reason| {
            HandlerError::Refused(
                McpRefusal::ServerSignInUnsupported {
                    binding: Box::new(binding.clone()),
                    reason,
                }
                .into(),
            )
        };
        let not_found = || {
            HandlerError::Refused(
                McpRefusal::ServerNotFound {
                    binding: Box::new(binding.clone()),
                }
                .into(),
            )
        };
        let provider = binding.provider();
        // The inventory lists each account's connectors too, so a connector is looked up here.
        let (declaration, accounts, provider_accounts) = self.find_declaration(binding).await?;
        let settings = declaration.sign_in_settings;
        // Checked before every other check, the entry's read among them, which reads the owner's
        // secret and may run the administrator's helper.
        let authorization_server_metadata = match settings
            .as_ref()
            .and_then(|settings| settings.authorization_server_metadata_url.as_deref())
            .map(Url::parse)
        {
            None => None,
            Some(Ok(metadata_address)) if metadata_address.scheme() == "https" => {
                Some(metadata_address)
            }
            Some(Ok(_)) => {
                return Err(unsupported(
                    McpServerSignInUnsupportedReason::MetadataAddressNotHttps,
                ));
            }
            Some(Err(_)) => {
                return Err(unsupported(
                    McpServerSignInUnsupportedReason::MetadataAddressUnreadable,
                ));
            }
        };
        if matches!(binding, McpServerBindingRef::Connector { .. }) {
            return Err(unsupported(
                McpServerSignInUnsupportedReason::NotReachedAtAddress,
            ));
        }
        let root = declared_root(binding);
        let check = |account| {
            crate::binding::check_policy(binding, &declaration.kept_out_by, root.as_ref(), account)
        };
        // A native sign-in belongs only to the selected account. An address sign-in can serve
        // any permitted account, even when a policy keeps the current one out.
        let policy_result = if declaration.native_signed_in.is_some() {
            check(provider_accounts.get(provider))
        } else if accounts.is_empty() {
            check(None)
        } else {
            let mut result = Ok(());
            for account in &accounts {
                result = check(Some(account));
                if result.is_ok() {
                    break;
                }
            }
            result
        };
        policy_result.map_err(|reason| HandlerError::Refused(reason.into()))?;
        let root_folder = root.as_ref().map(root_folder);
        let (server, scopes, every_project_rows, project_rows) = match declaration.config {
            McpServerConfigView::Stdio { .. } => {
                (SignInServer::Stdio, Vec::new(), Vec::new(), Vec::new())
            }
            // A WebSocket address is never an `http:` or `https:` one, so it reads no address.
            McpServerConfigView::Ws { .. } | McpServerConfigView::Unknown { .. } => {
                return Err(unsupported(
                    McpServerSignInUnsupportedReason::AddressUnreadable,
                ));
            }
            McpServerConfigView::Http {
                oauth_scopes,
                oauth_resource,
                ..
            }
            | McpServerConfigView::Sse {
                oauth_scopes,
                oauth_resource,
                ..
            } => {
                let Ok(driver) = self.providers.lookup(provider) else {
                    return Err(not_found());
                };
                let (every_project_rows, project_rows) = EnvironmentRowReads::read(self)
                    .await?
                    .rows_of(&self.projects, binding)
                    .await?;
                // Only a client its owner named has a secret its driver reads.
                let is_owner_client_secret_read = settings
                    .as_ref()
                    .is_some_and(|settings| settings.client_id.is_some());
                let entry_read = McpServerAddressRead {
                    binding: binding.clone(),
                    provider_account_id: provider_accounts.get(provider).cloned(),
                    root_folder: root_folder.clone(),
                    every_project_rows: every_project_rows.clone(),
                    project_rows: project_rows.clone(),
                };
                let entry = match driver
                    .read_mcp_sign_in_entry(entry_read, is_owner_client_secret_read)
                    .await
                {
                    Ok(entry) => entry,
                    // The inventory listed the binding and its entry left before this read.
                    Err(DriverError::NoPersonServerEntry(_)) => return Err(not_found()),
                    Err(error) => return Err(HandlerError::from(error)),
                };
                let address: McpServerAddress = match entry.address {
                    McpServerAddressReading::Declared(address) => address,
                    McpServerAddressReading::Unreadable => {
                        return Err(unsupported(
                            McpServerSignInUnsupportedReason::AddressUnreadable,
                        ));
                    }
                };
                let asks_offline_access_where_listed = settings
                    .as_ref()
                    .is_some_and(|settings| settings.asks_offline_access_where_listed);
                let mut owner_client = match owner_client_of(settings, entry.callback) {
                    Ok(owner_client) => owner_client,
                    Err(OwnerCallbackUnparsed) => {
                        return Err(unsupported(
                            McpServerSignInUnsupportedReason::OwnerCallbackUnserved,
                        ));
                    }
                };
                if let Some(owner) = owner_client.as_mut() {
                    owner.client_secret = entry.owner_client_secret;
                }
                (
                    SignInServer::Address(Box::new(AddressedServer::new(
                        address,
                        owner_client,
                        oauth_resource,
                        authorization_server_metadata,
                        asks_offline_access_where_listed,
                    ))),
                    oauth_scopes.unwrap_or_default(),
                    every_project_rows,
                    project_rows,
                )
            }
        };
        Ok(SignInTargetRead {
            is_native: declaration.native_signed_in.is_some(),
            target: SignInTarget {
                client_idempotency_key,
                binding: binding.clone(),
                server,
                root_folder,
                every_project_rows,
                project_rows,
            },
            scopes,
            provider_accounts,
        })
    }

    /// The whole address for sign-out. No metadata or client secret is needed to remove a sign-in.
    pub(super) async fn read_sign_out_address(
        &self,
        declaration: &McpServerDeclaration,
        provider_accounts: &ProviderAccounts,
    ) -> Result<Option<McpServerAddress>, HandlerError> {
        let binding = &declaration.binding;
        let refused = |refusal: McpRefusal| HandlerError::Refused(refusal.into());
        let unsupported = |reason| {
            refused(McpRefusal::ServerSignInUnsupported {
                binding: Box::new(binding.clone()),
                reason,
            })
        };
        let not_found = || {
            refused(McpRefusal::ServerNotFound {
                binding: Box::new(binding.clone()),
            })
        };
        if matches!(binding, McpServerBindingRef::Connector { .. }) {
            return Err(unsupported(
                McpServerSignInUnsupportedReason::NotReachedAtAddress,
            ));
        }
        match declaration.config {
            McpServerConfigView::Stdio { .. } => Err(unsupported(
                McpServerSignInUnsupportedReason::NotReachedAtAddress,
            )),
            McpServerConfigView::Ws { .. } | McpServerConfigView::Unknown { .. } => Err(
                unsupported(McpServerSignInUnsupportedReason::AddressUnreadable),
            ),
            McpServerConfigView::Http { .. } | McpServerConfigView::Sse { .. } => {
                let driver = self.providers.lookup(binding.provider())?;
                match self
                    .read_address(driver.as_ref(), binding, provider_accounts)
                    .await?
                {
                    Ok(McpServerAddressReading::Declared(address)) => Ok(Some(address)),
                    Ok(McpServerAddressReading::Unreadable) => Ok(None),
                    Err(DriverError::NoPersonServerEntry(_)) => Err(not_found()),
                    Err(error) => Err(HandlerError::from(error)),
                }
            }
        }
    }

    /// Reads the declaration and distinguishes an unreadable source from a missing binding.
    pub(super) async fn find_declaration(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<
        (
            McpServerDeclaration,
            Vec<ProviderAccountId>,
            ProviderAccounts,
        ),
        HandlerError,
    > {
        let mut read = self.inventory.read_declarations(binding.provider()).await?;
        let provider_accounts = self.read_provider_accounts().await?;
        read.unread
            .check_binding(binding, provider_accounts.get(binding.provider()))
            .map_err(|reason| HandlerError::Refused(reason.into()))?;
        if let Some(declaration) = read
            .declarations
            .into_iter()
            .find(|declaration| declaration.binding == *binding)
        {
            // An account without a policy answer cannot authorize a shared sign-in.
            let had_accounts = !read.accounts.is_empty();
            read.accounts.retain(|id| {
                !read
                    .unread
                    .accounts
                    .iter()
                    .any(|failed| &failed.provider_account_id == id)
            });
            if had_accounts && read.accounts.is_empty() {
                return Err(HandlerError::Refused(
                    McpRefusal::ServerConfigUnreadable {
                        binding: Box::new(binding.clone()),
                    }
                    .into(),
                ));
            }
            return Ok((declaration, read.accounts, provider_accounts));
        }
        Err(HandlerError::Refused(
            read.unread.refuse_unlisted(binding).into(),
        ))
    }

    /// The whole address `binding`'s entry declares, read before a removal of it: `None` where
    /// the address does not read or the entry declares none, as a program's does. Fails as the
    /// accounts, the rows or the provider's driver fail, and refuses `provider.notFound` for a
    /// provider that is not registered.
    pub(crate) async fn read_declared_address(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<Option<McpServerAddress>, HandlerError> {
        let driver = self.providers.lookup(binding.provider())?;
        let provider_accounts = self.read_provider_accounts().await?;
        let reading = self
            .read_address(driver.as_ref(), binding, &provider_accounts)
            .await?;
        match reading {
            Ok(McpServerAddressReading::Declared(address)) => Ok(Some(address)),
            Ok(McpServerAddressReading::Unreadable) | Err(DriverError::NoPersonServerEntry(_)) => {
                Ok(None)
            }
            Err(error) => Err(HandlerError::from(error)),
        }
    }

    /// Every registered provider's remote bindings, each with the whole address it declares as
    /// read with its own rows, `None` where the address does not read; a program, a WebSocket
    /// server and a connector are left unread, and so is a binding whose entry left before its
    /// read. A detached project's folder counts as a project root, so the entries its files still
    /// declare are bindings here. The settings, the attached and detached roots and the accounts
    /// are read once, and each provider's addresses in one read. Fails as the inventory, the
    /// accounts, the rows or a driver fail.
    pub(crate) async fn read_remote_addresses(
        &self,
    ) -> Result<Vec<(McpServerBindingRef, Option<McpServerAddress>)>, HandlerError> {
        let internal = |error: Box<dyn Error + Send + Sync>| HandlerError::Internal(error);
        let provider_accounts = self.read_provider_accounts().await?;
        let mut rows = EnvironmentRowReads::read(self).await?;
        let detached_roots = self
            .projects
            .read_detached_roots()
            .await
            .map_err(|error| internal(Box::new(error)))?
            .iter()
            .map(detached_root_path)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| internal(Box::new(error)))?;
        let mut addresses = Vec::new();
        for (provider, declarations) in self
            .inventory
            .read_every_declaration(&detached_roots)
            .await?
        {
            let Ok(driver) = self.providers.lookup(&provider) else {
                continue;
            };
            addresses.extend(
                self.remote_addresses(
                    &provider,
                    driver.as_ref(),
                    declarations
                        .iter()
                        .filter(|declaration| declaration.native_signed_in.is_none()),
                    &provider_accounts,
                    &mut rows,
                )
                .await?,
            );
        }
        Ok(addresses)
    }

    async fn remote_addresses<'a>(
        &self,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
        declarations: impl Iterator<Item = &'a McpServerDeclaration> + Send,
        provider_accounts: &ProviderAccounts,
        rows: &mut EnvironmentRowReads,
    ) -> Result<Vec<(McpServerBindingRef, Option<McpServerAddress>)>, HandlerError> {
        let mut addresses = Vec::new();
        let mut requests = Vec::new();
        for declaration in declarations {
            let is_remote = matches!(
                declaration.config,
                McpServerConfigView::Http { .. } | McpServerConfigView::Sse { .. }
            );
            if !is_remote || matches!(declaration.binding, McpServerBindingRef::Connector { .. }) {
                continue;
            }
            let (every_project_rows, project_rows) =
                rows.rows_of(&self.projects, &declaration.binding).await?;
            requests.push(McpServerAddressRead {
                provider_account_id: provider_accounts.get(provider).cloned(),
                root_folder: declared_root(&declaration.binding)
                    .as_ref()
                    .map(root_folder),
                binding: declaration.binding.clone(),
                every_project_rows,
                project_rows,
            });
        }
        // A provider with no remote binding has no address to read, so its driver is not asked.
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let bindings: Vec<McpServerBindingRef> = requests
            .iter()
            .map(|request| request.binding.clone())
            .collect();
        for (binding, reading) in bindings
            .into_iter()
            .zip(driver.read_mcp_server_addresses(requests).await)
        {
            let address = match reading {
                Ok(McpServerAddressReading::Declared(address)) => Some(address),
                Ok(McpServerAddressReading::Unreadable) => None,
                Err(DriverError::NoPersonServerEntry(_)) => continue,
                Err(error) => return Err(HandlerError::from(error)),
            };
            addresses.push((binding, address));
        }

        Ok(addresses)
    }

    /// Matches the current full addresses against custody in a single driver read. The displayed
    /// address has lost its query. Each matched binding records whether native use requires proof.
    pub(crate) async fn signed_in_bindings(
        &self,
        custody: &Arc<SignInCustody>,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
        bindings: &[(McpBindingKey, McpBindingRow)],
    ) -> Result<HashMap<McpBindingKey, bool>, HandlerError> {
        let signed = custody.signed_in_servers();
        if signed.borrow().is_empty() {
            return Ok(HashMap::new());
        }
        let accounts = self.read_provider_accounts().await?;
        let mut rows = EnvironmentRowReads::read(self).await?;
        let addresses = self
            .remote_addresses(
                provider,
                driver,
                bindings.iter().map(|(_, row)| &row.declaration),
                &accounts,
                &mut rows,
            )
            .await?;
        let key = custody
            .address_key()
            .await
            .map_err(|error| HandlerError::Refused(McpRefusal::from(error).into()))?;
        let native_bindings: HashSet<_> = bindings
            .iter()
            .filter_map(|(key, row)| row.declaration.native_signed_in.map(|_| key))
            .collect();
        let mut marks = HashMap::new();
        for (binding, address) in addresses {
            let Some(address) = address else { continue };
            let digest = key.digest(&address);
            if !signed.borrow().contains(&digest) {
                continue;
            }
            let id = McpBindingKey::of(&binding);
            let native = native_bindings.contains(&id);
            let proof = native
                && requires_proof(custody, &digest, &address)
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            marks.insert(id, proof);
        }
        Ok(marks)
    }

    // Reads `binding`'s whole address through `driver`, its provider's, with that provider's
    // account in `provider_accounts`, the binding's root folder and its own environment rows.
    async fn read_address(
        &self,
        driver: &dyn ProviderDriver,
        binding: &McpServerBindingRef,
        provider_accounts: &ProviderAccounts,
    ) -> Result<Result<McpServerAddressReading, DriverError>, HandlerError> {
        let (every_project_rows, project_rows) = EnvironmentRowReads::read(self)
            .await?
            .rows_of(&self.projects, binding)
            .await?;
        Ok(driver
            .read_mcp_server_addresses(vec![McpServerAddressRead {
                binding: binding.clone(),
                provider_account_id: provider_accounts.get(binding.provider()).cloned(),
                root_folder: declared_root(binding).as_ref().map(root_folder),
                every_project_rows,
                project_rows,
            }])
            .await
            .pop()
            .expect("a driver answers one reading per read"))
    }

    // Each registered provider's current account; a provider with none is left out.
    async fn read_provider_accounts(&self) -> Result<ProviderAccounts, HandlerError> {
        let reader = self
            .provider_accounts
            .require_port()
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let mut provider_accounts = ProviderAccounts::new();
        for (provider, _driver) in self.providers.drivers() {
            match reader
                .current_account(provider.clone())
                .await
                .map_err(HandlerError::Internal)?
            {
                CurrentProviderAccount::Current(provider_account_id) => {
                    provider_accounts.insert(provider.clone(), provider_account_id);
                }
                CurrentProviderAccount::NoneRegistered => {}
            }
        }
        Ok(provider_accounts)
    }
}

/// Reads the actual token type. Support for a proof algorithm alone does not require its use.
pub(super) async fn requires_proof(
    custody: &Arc<SignInCustody>,
    digest: &super::address_digest::ServerAddressDigest,
    address: &McpServerAddress,
) -> Result<bool, SignInCustodyError> {
    Ok(custody
        .credential_store(digest, address)
        .held()
        .await?
        .as_ref()
        .and_then(|held| held.credentials.token_response.as_ref())
        .is_some_and(|response| {
            response
                .token_type()
                .as_ref()
                .eq_ignore_ascii_case(DPOP_AUTHORIZATION_SCHEME)
        }))
}

impl OwnerClientSecretReads for SignInTargetReads {
    fn read_owner_client_secret<'read>(
        &'read self,
        binding: &'read McpServerBindingRef,
    ) -> BoxFuture<'read, Result<Option<SecretString>, HandlerError>> {
        async move {
            let driver = self.providers.lookup(binding.provider())?;
            let provider_accounts = self.read_provider_accounts().await?;
            let (every_project_rows, project_rows) = EnvironmentRowReads::read(self)
                .await?
                .rows_of(&self.projects, binding)
                .await?;
            driver
                .read_mcp_owner_client_secret(McpServerAddressRead {
                    binding: binding.clone(),
                    provider_account_id: provider_accounts.get(binding.provider()).cloned(),
                    root_folder: declared_root(binding).as_ref().map(root_folder),
                    every_project_rows,
                    project_rows,
                })
                .await
                .map_err(HandlerError::from)
        }
        .boxed()
    }
}

impl EnvironmentRowReads {
    // The settings and the attached roots `reads` reads from. Fails as either read fails.
    async fn read(reads: &SignInTargetReads) -> Result<Self, HandlerError> {
        let internal = |error: Box<dyn Error + Send + Sync>| HandlerError::Internal(error);
        let every_project_rows = reads
            .machine_settings
            .read_machine_settings()
            .await
            .map_err(internal)?
            .environment_rows;
        let attached_roots = reads
            .projects
            .read_attached_roots()
            .await
            .map_err(|error| internal(Box::new(error)))?;
        Ok(Self {
            every_project_rows,
            attached_roots,
            project_rows: HashMap::new(),
        })
    }

    // The `Every project` rows, and the rows of the project whose attached root is a `project` or
    // `local` binding's root, read from `projects` once per project; no project's rows for any
    // other binding, or for a root no attached project holds, as a session outside a project
    // reads none.
    async fn rows_of(
        &mut self,
        projects: &ProjectRecords,
        binding: &McpServerBindingRef,
    ) -> Result<(Vec<EnvironmentRow>, Vec<EnvironmentRow>), HandlerError> {
        let internal = |error: Box<dyn Error + Send + Sync>| HandlerError::Internal(error);
        let every_project_rows = self.every_project_rows.clone();
        let (scope_ref, place) = match binding {
            McpServerBindingRef::Project {
                scope_ref, place, ..
            }
            | McpServerBindingRef::Local {
                scope_ref, place, ..
            } => (scope_ref, place),
            McpServerBindingRef::User { .. }
            | McpServerBindingRef::Plugin { .. }
            | McpServerBindingRef::Connector { .. }
            | McpServerBindingRef::Managed { .. } => return Ok((every_project_rows, Vec::new())),
        };
        let mut project_id = None;
        for root in &self.attached_roots {
            let root_path = attached_root_path(root).map_err(|error| internal(Box::new(error)))?;
            if root_path.path == *scope_ref && root_path.place == *place {
                project_id = Some(root.project_id);
                break;
            }
        }
        let Some(project_id) = project_id else {
            return Ok((every_project_rows, Vec::new()));
        };
        if let Some(rows) = self.project_rows.get(&project_id) {
            return Ok((every_project_rows, rows.clone()));
        }
        let rows = projects
            .read_entry(project_id)
            .await
            .map_err(|error| internal(Box::new(error)))?
            .map_or_default(|entry| entry.environment_rows);
        self.project_rows.insert(project_id, rows.clone());
        Ok((every_project_rows, rows))
    }
}

// A provider's callback belongs only to the client read with it. Never use an older
// declaration's client id with the new client's redirect or secret.
fn owner_client_of(
    sign_in_settings: Option<McpServerSignInSettings>,
    provider_callback: Option<McpSignInCallback>,
) -> Result<Option<OwnerIssuedClient>, OwnerCallbackUnparsed> {
    let (client_id, callback_url) =
        sign_in_settings.map_or_default(|settings| (settings.client_id, settings.callback_url));
    let callback = match provider_callback {
        Some(McpSignInCallback::Reported {
            client_id: ref reported,
            ..
        }) if client_id.as_ref() != Some(reported) => return Err(OwnerCallbackUnparsed),
        Some(callback) => Some(callback),
        None => callback_url
            .map(|callback_url| RedirectAddress::parse(&callback_url))
            .transpose()
            .map_err(|_error| OwnerCallbackUnparsed)?
            .map(McpSignInCallback::Declared),
    };
    if client_id.is_none() && callback.is_none() {
        return Ok(None);
    }
    Ok(Some(OwnerIssuedClient {
        client_id,
        client_secret: None,
        callback,
    }))
}

#[cfg(test)]
pub(crate) mod tests;
