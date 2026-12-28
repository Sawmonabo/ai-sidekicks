//! The server an MCP sign-in reaches, read from its binding: the provider's declaration, the whole
//! address the binding's entry declares as its driver reads it, never the stripped one the
//! inventory serves, the client the server's owner issued with the secret its driver reads for it,
//! held only in memory, the scopes and the resource the entry asks for, the `https:` address its
//! authorization server's metadata is read at where the entry names one, the binding's project
//! root on this computer, the environment rows that fill the address's variables and each
//! provider's current account.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use oauth2::TokenResponse as _;
use sidekicks_contracts::dpop::DPOP_AUTHORIZATION_SCHEME;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::mcp::governance::McpServerSignInUnsupportedReason;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::config::{McpServerAddress, McpServerConfigView};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInCallback, McpSignInEntryReading,
    McpSignInPurpose, McpSignInSelection, RedirectAddress,
};
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountSignIn, McpNativeSignInState, McpServerDeclaration, McpServerSignInSettings,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountReader};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::project::records::{AttachedProjectRoot, ProjectRecords};

use crate::binding::resolver::{McpBindingRow, attached_root_path, detached_root_path};
use crate::binding::store::McpBindingKey;
use crate::binding::{declared_root, root_folder};
use crate::errors::McpRefusal;
use crate::inventory_service::unread_config::McpUnreadConfig;
use crate::inventory_service::{McpInventoryService, managed, readable_accounts};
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

pub(super) mod authority;
use authority::{ObservedTarget, observed_sign_in};
pub use authority::{OwnerClientSecretReads, SignInSource};

pub(super) enum SignInRead<'a> {
    Command,
    Review {
        owner: Option<&'a ProviderAccountId>,
    },
}

/// A sign-in's target as read: the target, the scopes its entry asks for and the account each
/// provider's flow runs for.
pub(crate) struct SignInTargetRead {
    /// The binding and how its server is reached.
    pub(crate) target: SignInTarget,
    /// The scopes the entry asks for; none where it names none.
    pub(crate) scopes: Vec<String>,
    /// Each provider's current account; a provider with none offers no flow.
    pub(crate) provider_accounts: ProviderAccounts,
}

/// The action the inventory may offer, independently of an existing sign-in.
#[derive(Default)]
pub(crate) struct InventorySignIn {
    /// Identifies the displayed declaration or exact shared grant for a later action.
    pub(crate) observed: Option<Sha256Hex>,
    /// This endpoint has a sign-in route allowed by policy and available accounts.
    pub(crate) permitted: bool,
    /// The provider can revoke the native sign-in or the shared grant is still held.
    pub(crate) can_sign_out: bool,
    /// The stored token requires proof of possession.
    pub(crate) requires_proof: bool,
}

struct RemoteServer<'a> {
    declaration: &'a McpServerDeclaration,
    account: Result<Option<ProviderAccountId>, HandlerError>,
}

// A loaded status may omit its config. It can protect the last declared
// address through sign-out and cleanup, never authorize a new sign-in.
fn check_grant_source(
    declaration: &McpServerDeclaration,
) -> Result<(), McpServerSignInUnsupportedReason> {
    match (
        &declaration.binding,
        &declaration.config,
        &declaration.account_sign_in,
    ) {
        (McpServerBindingRef::Connector { .. }, _, _)
        | (_, McpServerConfigView::Stdio { .. }, _) => {
            Err(McpServerSignInUnsupportedReason::NotReachedAtAddress)
        }
        (_, McpServerConfigView::Http { .. } | McpServerConfigView::Sse { .. }, _)
        | (
            McpServerBindingRef::Managed { .. },
            McpServerConfigView::Unknown { .. },
            Some(McpAccountSignIn::Managed {
                loaded: true,
                revision: None,
                may_have_remote_grant: true,
                ..
            }),
        ) => Ok(()),
        (_, McpServerConfigView::Ws { .. } | McpServerConfigView::Unknown { .. }, _) => {
            Err(McpServerSignInUnsupportedReason::AddressUnreadable)
        }
    }
}

// An address may be resolved only for an account that could authorize sign-in.
// Keep denied declarations for sign-out by their last declared digest.
fn remote_servers<'a>(
    declarations: impl Iterator<Item = &'a McpServerDeclaration>,
    accounts: &[ProviderAccountId],
    selected: Option<&ProviderAccountId>,
) -> Vec<RemoteServer<'a>> {
    declarations
        .filter(|declaration| check_grant_source(declaration).is_ok())
        .map(|declaration| RemoteServer {
            declaration,
            account: authority::permitted_account(declaration, accounts, selected),
        })
        .collect()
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
        observed: Option<&Sha256Hex>,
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
        let (declaration, accounts, mut provider_accounts) =
            self.find_declaration(binding, SignInRead::Command).await?;
        authority::check_target(&declaration, observed, ObservedTarget::Declaration)?;
        let settings = declaration.sign_in_settings.as_ref();
        // Validate metadata before reading the owner's secret or running a helper.
        let authorization_server_metadata =
            authority::metadata_address(settings).map_err(unsupported)?;
        if matches!(binding, McpServerBindingRef::Connector { .. }) {
            return Err(unsupported(
                McpServerSignInUnsupportedReason::NotReachedAtAddress,
            ));
        }
        let root = declared_root(binding);
        let selected = provider_accounts.get(provider).cloned();
        let account = authority::permitted_account(&declaration, &accounts, selected.as_ref())?;
        if let Some(id) = &account {
            provider_accounts.insert(provider.clone(), id.clone());
        } else {
            provider_accounts.remove(provider);
        }
        let mut source = SignInSource {
            binding: binding.clone(),
            account,
            selected,
            native: declaration.native_sign_in().is_some(),
            profile: None,
        };
        let root_folder = root.as_ref().map(root_folder);
        let (server, scopes, every_project_rows, project_rows) = match &declaration.config {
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
                let entry_read = McpServerAddressRead {
                    binding: binding.clone(),
                    provider_account_id: provider_accounts.get(provider).cloned(),
                    root_folder: root_folder.clone(),
                    every_project_rows: every_project_rows.clone(),
                    project_rows: project_rows.clone(),
                };
                let entry = match driver
                    .read_mcp_sign_in_entry(
                        entry_read,
                        McpSignInSelection {
                            settings: settings.cloned(),
                            purpose: McpSignInPurpose::Launch {
                                reported_endpoint: match &declaration.account_sign_in {
                                    Some(McpAccountSignIn::Reported { endpoint, .. }) => {
                                        Some(*endpoint)
                                    }
                                    _ => None,
                                },
                            },
                        },
                    )
                    .await
                {
                    Ok(McpSignInEntryReading::Selected(entry)) => entry,
                    Ok(McpSignInEntryReading::Changed) => return Err(authority::changed(binding)),
                    // The inventory listed the binding and its entry left before this read.
                    Err(DriverError::NoPersonServerEntry(_)) => return Err(not_found()),
                    Err(error) => return Err(HandlerError::from(error)),
                };
                source.profile = Some(entry.profile);
                let address: McpServerAddress = match entry.address {
                    McpServerAddressReading::Declared(address) => address,
                    McpServerAddressReading::Unreadable => {
                        return Err(unsupported(
                            McpServerSignInUnsupportedReason::AddressUnreadable,
                        ));
                    }
                };
                let asks_offline_access_where_listed =
                    settings.is_some_and(|settings| settings.asks_offline_access_where_listed);
                let mut owner_client =
                    match owner_client_of(declaration.sign_in_settings, entry.callback) {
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
                        oauth_resource.clone(),
                        authorization_server_metadata,
                        asks_offline_access_where_listed,
                    ))),
                    oauth_scopes.clone().unwrap_or_default(),
                    every_project_rows,
                    project_rows,
                )
            }
        };
        Ok(SignInTargetRead {
            target: SignInTarget {
                client_idempotency_key,
                source,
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
        accounts: &[ProviderAccountId],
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
        check_grant_source(declaration).map_err(unsupported)?;
        let driver = self.providers.lookup(binding.provider())?;
        let Ok(account) = authority::permitted_account(
            declaration,
            accounts,
            provider_accounts.get(binding.provider()),
        ) else {
            return Ok(None);
        };
        match self.read_address(driver.as_ref(), binding, account).await? {
            Ok(McpServerAddressReading::Declared(address)) => Ok(Some(address)),
            Ok(McpServerAddressReading::Unreadable) => Ok(None),
            Err(DriverError::NoPersonServerEntry(_)) => Err(not_found()),
            Err(error) => Err(HandlerError::from(error)),
        }
    }

    /// Reads the declaration and distinguishes an unreadable source from a missing binding.
    pub(super) async fn find_declaration(
        &self,
        binding: &McpServerBindingRef,
        purpose: SignInRead<'_>,
    ) -> Result<
        (
            McpServerDeclaration,
            Vec<ProviderAccountId>,
            ProviderAccounts,
        ),
        HandlerError,
    > {
        let (check, owner) = match purpose {
            SignInRead::Command => (Some(binding), None),
            SignInRead::Review { owner } => (None, owner),
        };
        let read = self
            .inventory
            .read_declarations(binding.provider(), check)
            .await?;
        let provider_accounts = self.read_provider_accounts().await?;
        read.unread
            .check_binding(binding, None)
            .map_err(|reason| HandlerError::Refused(reason.into()))?;
        let selected = provider_accounts.get(binding.provider());
        let accounts = readable_accounts(&read.accounts, &read.unread);
        let readable = accounts.as_deref().unwrap_or_default();
        if let Some(declaration) =
            read.declarations
                .into_iter()
                .filter(|declaration| declaration.binding == *binding)
                .min_by(|left, right| {
                    managed::preference(left, readable, owner.or(selected))
                        .cmp(&managed::preference(right, readable, owner.or(selected)))
                })
        {
            authority::check_route(&declaration, selected)?;
            // An account without a policy answer cannot authorize a shared sign-in.
            let accounts = accounts.ok_or_else(|| authority::changed(binding))?;
            return Ok((declaration, accounts, provider_accounts));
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
        declaration: &McpServerDeclaration,
        accounts: Option<&[ProviderAccountId]>,
    ) -> Result<Option<McpServerAddress>, HandlerError> {
        let binding = &declaration.binding;
        let Some(accounts) = accounts else {
            return Ok(None);
        };
        if !matches!(
            declaration.config,
            McpServerConfigView::Http { .. } | McpServerConfigView::Sse { .. }
        ) {
            return Ok(None);
        }
        let driver = self.providers.lookup(binding.provider())?;
        let provider_accounts = self.read_provider_accounts().await?;
        let Ok(account) = authority::permitted_account(
            declaration,
            accounts,
            provider_accounts.get(binding.provider()),
        ) else {
            return Ok(None);
        };
        let reading = self.read_address(driver.as_ref(), binding, account).await?;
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
            let selected = provider_accounts.get(&provider);
            let accounts = &declarations.accounts;
            let mut servers = remote_servers(
                declarations
                    .declarations
                    .iter()
                    .filter(|declaration| declaration.native_sign_in().is_none()),
                accounts,
                selected,
            );
            // Keep every address for cleanup. If the old one disappeared, the
            // inventory's preferred declaration supplies the replacement.
            servers.sort_by(|left, right| {
                managed::preference(left.declaration, accounts, selected).cmp(&managed::preference(
                    right.declaration,
                    accounts,
                    selected,
                ))
            });
            addresses.extend(
                self.remote_addresses(driver.as_ref(), servers, &mut rows)
                    .await?,
            );
        }
        Ok(addresses)
    }

    async fn remote_addresses(
        &self,
        driver: &dyn ProviderDriver,
        servers: Vec<RemoteServer<'_>>,
        rows: &mut EnvironmentRowReads,
    ) -> Result<Vec<(McpServerBindingRef, Option<McpServerAddress>)>, HandlerError> {
        let mut addresses = Vec::new();
        let mut requests = Vec::new();
        for RemoteServer {
            declaration,
            account,
        } in servers
        {
            let Ok(provider_account_id) = account else {
                addresses.push((declaration.binding.clone(), None));
                continue;
            };
            let (every_project_rows, project_rows) =
                rows.rows_of(&self.projects, &declaration.binding).await?;
            requests.push(McpServerAddressRead {
                provider_account_id,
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
            return Ok(addresses);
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

    /// Reports which sign-ins this read can start, even when custody is empty.
    /// Only permitted entries can supply a full address to the driver.
    pub(crate) async fn inventory_sign_ins(
        &self,
        custody: &Arc<SignInCustody>,
        provider: &ProviderId,
        bindings: &[(McpBindingKey, McpBindingRow)],
        accounts: &[ProviderAccountId],
        selected: Option<&ProviderAccountId>,
        unread: &McpUnreadConfig,
    ) -> Result<HashMap<McpBindingKey, InventorySignIn>, HandlerError> {
        let mut servers = remote_servers(
            bindings
                .iter()
                .map(|(_, row)| &row.declaration)
                .filter(|declaration| {
                    unread.check_binding(&declaration.binding, None).is_ok()
                        && authority::check_route(declaration, selected).is_ok()
                }),
            accounts,
            selected,
        );
        let driver = self.providers.lookup(provider)?;
        let mut marks = HashMap::new();
        let mut addresses = HashMap::new();
        servers.retain(|server| {
            let declaration = server.declaration;
            let binding = &declaration.binding;
            let native = declaration.native_sign_in();
            let reachable = native.is_none()
                || authority::native_flow(&driver, binding, accounts, selected).is_ok();
            let permitted = reachable && server.account.is_ok();
            if !permitted {
                // An unreadable declaration can still name a previous grant.
                addresses.insert(McpBindingKey::of(binding), None);
            }
            marks.insert(
                McpBindingKey::of(binding),
                InventorySignIn {
                    observed: Some(observed_sign_in(declaration, ObservedTarget::Declaration)),
                    // A status row alone cannot identify an entry for launch.
                    // It may still have a shared grant that can be removed.
                    permitted: permitted && declaration.sign_in_endpoint().is_some(),
                    can_sign_out: native == Some(McpNativeSignInState::Revocable) && reachable,
                    requires_proof: false,
                },
            );
            permitted
        });
        let signed = custody.signed_in_servers();
        if signed.borrow().is_empty() {
            return Ok(marks);
        }
        if !servers.is_empty() {
            let mut rows = EnvironmentRowReads::read(self).await?;
            for (binding, address) in self
                .remote_addresses(driver.as_ref(), servers, &mut rows)
                .await?
            {
                addresses.insert(McpBindingKey::of(&binding), address);
            }
        }
        let key = if addresses.values().any(Option::is_some) {
            Some(
                custody
                    .address_key()
                    .await
                    .map_err(|error| HandlerError::Refused(McpRefusal::from(error).into()))?,
            )
        } else {
            None
        };
        for (id, row) in bindings {
            let Some(mark) = marks.get_mut(id) else {
                continue;
            };
            let address = addresses.get(id);
            if address.is_none() {
                // The provider no longer lists this entry.
                mark.permitted = false;
                mark.can_sign_out = false;
                continue;
            }
            let native = row.declaration.native_sign_in().is_some();
            if let (Some(Some(address)), Some(key)) = (address, &key) {
                let digest = key.digest(address);
                if signed.borrow().contains(&digest) {
                    if native {
                        mark.requires_proof = requires_proof(custody, &digest, address)
                            .await
                            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                    } else {
                        mark.can_sign_out = true;
                        mark.observed = Some(observed_sign_in(
                            &row.declaration,
                            ObservedTarget::SharedGrant(&digest),
                        ));
                    }
                }
            } else if !native {
                // A keep-out or an unreadable address leaves the previous address
                // available to sign-out. A different resolved address never does.
                if let Some(digest) = row
                    .stored
                    .as_ref()
                    .and_then(|stored| stored.last_declared_address_digest.as_ref())
                    .filter(|digest| signed.borrow().contains(*digest))
                {
                    mark.can_sign_out = true;
                    mark.observed = Some(observed_sign_in(
                        &row.declaration,
                        ObservedTarget::SharedGrant(digest),
                    ));
                }
            }
        }
        Ok(marks)
    }

    // Reads `binding`'s whole address through `driver`, its provider's, with that provider's
    // permitted account, the binding's root folder and its own environment rows.
    async fn read_address(
        &self,
        driver: &dyn ProviderDriver,
        binding: &McpServerBindingRef,
        provider_account_id: Option<ProviderAccountId>,
    ) -> Result<Result<McpServerAddressReading, DriverError>, HandlerError> {
        let (every_project_rows, project_rows) = EnvironmentRowReads::read(self)
            .await?
            .rows_of(&self.projects, binding)
            .await?;
        Ok(driver
            .read_mcp_server_addresses(vec![McpServerAddressRead {
                binding: binding.clone(),
                provider_account_id,
                root_folder: declared_root(binding).as_ref().map(root_folder),
                every_project_rows,
                project_rows,
            }])
            .await
            .pop()
            .expect("a driver answers one reading per read"))
    }

    /// The same account used to choose a managed row and authorize its displayed action.
    pub(crate) async fn read_provider_account(
        &self,
        provider: &ProviderId,
    ) -> Result<Option<ProviderAccountId>, HandlerError> {
        let reader = self
            .provider_accounts
            .require_port()
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        Ok(
            match reader
                .current_account(provider.clone())
                .await
                .map_err(HandlerError::Internal)?
            {
                CurrentProviderAccount::Current(account) => Some(account),
                CurrentProviderAccount::NoneRegistered => None,
            },
        )
    }

    // Each registered provider's current account; a provider with none is left out.
    async fn read_provider_accounts(&self) -> Result<ProviderAccounts, HandlerError> {
        let mut provider_accounts = ProviderAccounts::new();
        for (provider, _driver) in self.providers.drivers() {
            if let Some(account) = self.read_provider_account(provider).await? {
                provider_accounts.insert(provider.clone(), account);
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
