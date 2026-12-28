//! The MCP server inventory: every binding each provider's driver reads, joined with its status,
//! what the binding store keeps for it and its server's newest tools, as `mcp.server.list` and
//! `mcp.server.read` answer it. Each read reads every source again and keeps nothing between
//! reads: a refresh's probe readings go to the status tracker, which the next read reads. A
//! page's read also asks each driver for its provider's own verdict on each plugin that declares a
//! server, which that read alone draws over the tracker's reading and never records.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, OnceLock, Weak};

use futures::future::join_all;
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::inventory::{McpOverrideOrigin, McpServerInventoryEntry};
use sidekicks_contracts::mcp::server::policy::McpProviderPolicy;
use sidekicks_contracts::mcp::server::requests::{
    McpAccountReadFailure, McpConfigFileReadFailure, McpProviderReadFailure, McpRootReadFailure,
    McpServerListRequest, McpServerListResponse,
};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::wire::text::{TextError, is_ecmascript_whitespace};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::{RedactedError, sanitize_failure_chain, sanitize_failure_reason};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::homes::{AccountHome, AccountHomesReadError, read_account_homes};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{
    McpPluginCheck, McpProbeScope, McpServerDeclaration, McpServersReadRequest,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::project::records::{ProjectReadError, ProjectRecords};

use self::provider_read_ask::McpProviderReadAsk;
use self::unread_config::McpUnreadConfig;
use crate::binding::declared_root;
use crate::binding::resolver::{
    McpAccountsAsked, McpAttributionTable, McpBindingRow, attached_root_path,
};
use crate::binding::store::{McpBindingKey, McpBindingLanding, McpBindingStore};
use crate::errors::McpRefusal;
use crate::sign_in::credential_store::SignInCustody;
use crate::sign_in::server::SignInTargetReads;
use crate::status::McpServerStatusTracker;
use crate::status::machine_probe::{
    McpMachineProbeGate, McpMachineProbeTurn, wait_for_machine_probe,
};

mod entry;
pub(crate) mod managed;
mod provider_read;
mod provider_read_ask;
mod reconnect;
pub(crate) mod tool;
pub(crate) mod unread_config;

/// What the inventory reads: the providers' drivers, the database the accounts are read from, the
/// attached projects, the binding store, the bindings' statuses, the attribution table each read
/// refreshes and the gate that keeps one machine probe per provider.
pub struct McpInventorySources {
    /// The registered providers, each with its driver.
    pub providers: Arc<ProviderRegistry>,
    /// The read pool the provider accounts are read on.
    pub reads: Arc<DatabaseReadPool>,
    /// The attached projects, whose roots each driver reads.
    pub projects: Arc<ProjectRecords>,
    /// The bindings' switches, tool overrides and per-project switches.
    pub store: McpBindingStore,
    /// Each binding's status and its server's newest tool names.
    pub tracker: Arc<McpServerStatusTracker>,
    /// Which binding a server name a session reports resolves to, replaced at each read.
    pub attribution: Arc<McpAttributionTable>,
    /// Which providers a machine probe runs for.
    pub probe_gate: Arc<McpMachineProbeGate>,
}

/// Why the inventory did not answer: a binding it does not hold, or a source that could not be
/// read. A list fails only with the failure of a source every provider shares.
#[derive(Debug, thiserror::Error)]
pub enum McpInventoryError {
    /// No provider declares the binding asked for.
    #[error(transparent)]
    Refused(#[from] McpRefusal),
    /// The attached projects could not be read.
    #[error("the attached projects could not be read")]
    Projects(#[source] ProjectReadError),
    /// An attached project's stored root is no path a driver reads.
    #[error("an attached project's root is not a readable path")]
    ProjectRoot(#[source] TextError),
    /// The provider accounts could not be read.
    #[error("the provider accounts could not be read")]
    Accounts(#[source] AccountHomesReadError),
    /// A stored account of the provider has an id that is not an account id.
    #[error("a stored {} account's id is not an account id", .provider.as_str())]
    AccountId {
        /// The provider.
        provider: ProviderId,
    },
    /// A read of the server addresses for sign-in status failed.
    #[error("the provider's MCP sign-ins could not be read")]
    SignIns(#[source] HandlerError),
    /// A cleanup read must see all declarations before discarding an unused sign-in.
    #[error("the {} MCP server list is incomplete", .0.as_str())]
    IncompleteProvider(ProviderId),
    /// A provider's driver could not read its MCP servers.
    #[error("the {} driver could not read its MCP servers", .provider.as_str())]
    Driver {
        /// The provider.
        provider: ProviderId,
        /// The driver's failure.
        #[source]
        source: DriverError,
    },
}

/// The inventory `mcp.server.list` and `mcp.server.read` answer from. It keeps nothing between
/// reads.
pub struct McpInventoryService {
    /// Shared inputs for inventory reads, workflow selection and live reconnects.
    pub(crate) sources: McpInventorySources,
    /// Orders each workflow receipt claim against edits to its binding.
    pub(crate) binding_locks: Arc<KeyedLock<McpBindingKey>>,
    sign_ins: OnceLock<(Weak<SignInTargetReads>, Weak<SignInCustody>)>,
}

// One provider's rows, each keyed by its binding, and what part of its config the read could not
// take.
type McpProviderRows<Row> = (
    Vec<(McpBindingKey, Row)>,
    McpUnreadConfig,
    Vec<McpProviderPolicy>,
);

/// One provider's declarations as [`McpInventoryService::read_declarations`] reads them, with what
/// part of its config the read could not take.
pub(crate) struct McpProviderDeclarations {
    /// Accounts asked, including those which did not name a server.
    pub(crate) accounts: Vec<ProviderAccountId>,
    /// Every declaration the read took.
    pub(crate) declarations: Vec<McpServerDeclaration>,
    /// What the read could not take, which may declare a binding missing from `declarations`.
    pub(crate) unread: McpUnreadConfig,
}

/// The sources one read shares across its providers: each attached project with its root, the
/// roots the read adds besides and every account.
struct McpInventoryContext {
    attached_projects: Vec<(ProjectId, PlacedPath)>,
    extra_roots: Vec<PlacedPath>,
    accounts: Vec<AccountHome>,
}

// Keep the policy failures and requested accounts with the declaration. A reconnect
// can target legs on several accounts, independently of the currently selected one.
struct McpBindingRead {
    row: McpBindingRow,
    other_accounts: Vec<McpBindingRow>,
    unread: McpUnreadConfig,
    context: McpInventoryContext,
    stamp: u64,
}

// Another inventory can finish during a policy read. Retry a superseded read only.
const AUTHORIZATION_ATTEMPTS: usize = 3;

// Include the personal configuration and each account that will actually use it.
fn collect_plugin_checks(
    checks: &mut Vec<McpPluginCheck>,
    binding: &McpServerBindingRef,
    account: Option<&ProviderAccountId>,
    project: Option<&PlacedPath>,
    working: Option<&PlacedPath>,
    for_execution: bool,
) {
    for root in [project, working.or(project)] {
        for home in [None, account] {
            let check = McpPluginCheck {
                binding: binding.clone(),
                account: home.cloned(),
                root: root.cloned(),
                for_execution,
            };
            if !checks.contains(&check) {
                checks.push(check);
            }
        }
    }
}

impl McpInventoryService {
    /// An inventory over `sources`.
    pub fn new(sources: McpInventorySources) -> Self {
        Self {
            sources,
            binding_locks: Arc::new(KeyedLock::new()),
            sign_ins: OnceLock::new(),
        }
    }

    /// Links the inventory to the same address resolution used for sign-in, without a cycle.
    pub(crate) fn observe_sign_ins(
        &self,
        targets: &Arc<SignInTargetReads>,
        custody: &Arc<SignInCustody>,
    ) {
        self.sign_ins
            .set((Arc::downgrade(targets), Arc::downgrade(custody)))
            .expect("the daemon builds its sign-in commands once");
    }

    /// Every binding each provider declares, in the providers' order, each provider read on its
    /// own: a provider whose driver's read fails, or one of whose stored accounts has an id that is
    /// not one, is named with its cause beside the others' rows, and each root, account or
    /// provider-wide config file a driver could not read whole is named beside its provider's rows.
    /// A refresh has each driver read again what it keeps between reads and probe every binding it
    /// can, one probe per provider at a time: a refresh that finds its provider's probe running
    /// waits for it and reads what it recorded. Fails as a source every provider shares cannot be
    /// read.
    pub async fn list(
        &self,
        request: &McpServerListRequest,
    ) -> Result<McpServerListResponse, McpInventoryError> {
        let is_refresh = request.refresh == Some(true);
        let context = &self.read_context().await?;
        let providers = join_all(self.sources.providers.drivers().map(
            |(provider, driver)| async move {
                let rows = self
                    .list_provider(provider, driver.as_ref(), context, is_refresh)
                    .await;
                (provider, rows)
            },
        ))
        .await;
        let mut servers = Vec::new();
        let mut provider_policies = Vec::new();
        let mut failed_providers = Vec::new();
        let mut failed_roots = Vec::new();
        let mut failed_accounts = Vec::new();
        let mut failed_config_files = Vec::new();
        for (listed_provider, rows) in providers {
            match rows {
                Ok((rows, unread, policies)) => {
                    provider_policies.extend(policies);
                    servers.extend(rows.into_iter().map(|(_key, entry)| entry));
                    failed_roots.extend(unread.roots.into_iter().map(|failed| {
                        McpRootReadFailure {
                            provider: listed_provider.clone(),
                            root: failed.root,
                            cause: failed.cause,
                        }
                    }));
                    let accounts = unread
                        .accounts
                        .into_iter()
                        .map(|failed| failed.provider_account_id)
                        .chain(unread.connectors);
                    failed_accounts.extend(accounts.map(|provider_account_id| {
                        McpAccountReadFailure {
                            provider: listed_provider.clone(),
                            provider_account_id,
                        }
                    }));
                    failed_config_files.extend(unread.config_files.into_iter().map(|file| {
                        McpConfigFileReadFailure {
                            provider: listed_provider.clone(),
                            file,
                        }
                    }));
                }
                Err(McpInventoryError::Driver { provider, source }) => {
                    failed_providers.push(name_failed_provider(provider, &source));
                }
                Err(McpInventoryError::SignIns(error)) => {
                    failed_providers.push(name_failed_provider(listed_provider.clone(), &error));
                }
                Err(ref error @ McpInventoryError::AccountId { ref provider }) => {
                    failed_providers.push(name_failed_provider(provider.clone(), error));
                }
                Err(
                    error @ (McpInventoryError::IncompleteProvider(_)
                    | McpInventoryError::Refused(_)
                    | McpInventoryError::Projects(_)
                    | McpInventoryError::ProjectRoot(_)
                    | McpInventoryError::Accounts(_)),
                ) => return Err(error),
            }
        }
        Ok(McpServerListResponse {
            provider_policies,
            servers,
            failed_providers,
            failed_roots,
            failed_accounts,
            failed_config_files,
        })
    }

    /// The binding `binding` names. Refuses with [`McpRefusal::ServerNotFound`] where its
    /// provider is not registered or does not declare it, unless the part of the provider's config
    /// the read could not take may declare it, which answers
    /// [`McpRefusal::ServerConfigUnreadable`]; fails as a source cannot be read.
    pub async fn read(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<McpServerInventoryEntry, McpInventoryError> {
        self.read_binding(binding, McpProviderReadAsk::page()).await
    }

    /// The binding `binding` names as a change's answer reads it: as [`Self::read`] reads it, with
    /// `landing`'s row, where given, laid over what the store keeps, for an answer read before
    /// that row commits, and with no provider's plugin verdict, whose read may start a provider
    /// process. Refuses and fails as [`Self::read`] does.
    pub(crate) async fn read_change_answer(
        &self,
        binding: &McpServerBindingRef,
        landing: Option<McpBindingLanding<'_>>,
    ) -> Result<McpServerInventoryEntry, McpInventoryError> {
        self.read_binding(binding, McpProviderReadAsk::change_answer(landing))
            .await
    }

    // The binding `binding` names, read as `ask` asks.
    async fn read_binding(
        &self,
        binding: &McpServerBindingRef,
        ask: McpProviderReadAsk<'_>,
    ) -> Result<McpServerInventoryEntry, McpInventoryError> {
        let key = McpBindingKey::of(binding);
        let not_found = || McpRefusal::ServerNotFound {
            binding: Box::new(binding.clone()),
        };
        let (provider, driver) = self
            .sources
            .providers
            .drivers()
            .find(|(provider, _driver)| **provider == key.provider)
            .ok_or_else(not_found)?;
        let context = self.read_context().await?;
        let for_change = !ask.asks_plugin_verdicts;
        let (entries, unread, _) = self
            .read_provider_rows(provider, driver.as_ref(), &context, ask)
            .await?;
        if for_change {
            self.check_binding(binding, &unread).await?;
        }
        entries
            .into_iter()
            .find(|(entry_key, _entry)| *entry_key == key)
            .map(|(_key, entry)| entry)
            .ok_or_else(|| unread.refuse_unlisted(binding).into())
    }

    /// Resolves a tool change against the current account. Refuses missing declarations
    /// and incomplete policy reads without starting a plugin or a probe.
    pub(crate) async fn resolve_for_change(
        &self,
        binding: &McpServerBindingRef,
        driver: &dyn ProviderDriver,
    ) -> Result<McpBindingRow, McpInventoryError> {
        let read = self
            .resolve_binding(binding, driver, self.read_context().await?, false, &[])
            .await?;
        self.check_binding(binding, &read.unread).await?;
        Ok(read.row)
    }

    async fn resolve_binding(
        &self,
        binding: &McpServerBindingRef,
        driver: &dyn ProviderDriver,
        context: McpInventoryContext,
        asks_plugin_verdicts: bool,
        checks: &[McpPluginCheck],
    ) -> Result<McpBindingRead, McpInventoryError> {
        for _ in 0..AUTHORIZATION_ATTEMPTS {
            let ask = McpProviderReadAsk {
                asks_plugin_verdicts,
                plugin_checks: checks.to_vec(),
                ..McpProviderReadAsk::declarations()
            };
            let (rows, unread, _) = self
                .read_resolved_rows(binding.provider(), driver, &context, ask)
                .await?;
            let Some(stamp) = unread.stamp else {
                return Err(McpRefusal::BindingStoreUnavailable {
                    cause: None,
                    source: None,
                }
                .into());
            };
            if !self
                .sources
                .attribution
                .is_current_read(binding.provider(), stamp)
            {
                continue;
            }
            let mut matches = rows
                .into_iter()
                .filter(|(_, row)| row.declaration.binding == *binding)
                .map(|(_, row)| row);
            let row = matches.next().ok_or_else(|| {
                if checks.iter().any(|check| {
                    unread
                        .roots
                        .iter()
                        .any(|failure| check.root.as_ref() == Some(&failure.root))
                }) {
                    McpRefusal::ServerConfigUnreadable {
                        binding: Box::new(binding.clone()),
                    }
                } else {
                    unread.refuse_unlisted(binding)
                }
            })?;
            return Ok(McpBindingRead {
                row,
                other_accounts: matches.collect(),
                unread,
                context,
                stamp,
            });
        }
        Err(McpRefusal::ServerConfigUnreadable {
            binding: Box::new(binding.clone()),
        }
        .into())
    }

    /// Every declaration `provider` holds across the attached roots and its accounts, read as a
    /// list reads it, with no probe, and what part of its config the read could
    /// not take; a provider that is not registered declares none. Fails as a source or the
    /// provider's driver cannot be read. Only a sign-in command requests a fresh policy check.
    pub(crate) async fn read_declarations(
        &self,
        provider: &ProviderId,
        sign_in_check: Option<&McpServerBindingRef>,
    ) -> Result<McpProviderDeclarations, McpInventoryError> {
        let Some((provider, driver)) = self
            .sources
            .providers
            .drivers()
            .find(|(registered, _driver)| *registered == provider)
        else {
            return Ok(McpProviderDeclarations {
                accounts: Vec::new(),
                declarations: Vec::new(),
                unread: McpUnreadConfig::default(),
            });
        };
        let context = self.read_context().await?;
        let (rows, unread, _) = self
            .read_resolved_rows(
                provider,
                driver.as_ref(),
                &context,
                McpProviderReadAsk {
                    sign_in_check,
                    ..McpProviderReadAsk::declarations()
                },
            )
            .await?;
        Ok(McpProviderDeclarations {
            accounts: provider_account_ids(provider, &context)?,
            declarations: rows
                .into_iter()
                .map(|(_key, row)| row.declaration)
                .collect(),
            unread,
        })
    }

    /// Every registered provider's declarations, in the registry's order, read as
    /// [`Self::read_declarations`] reads one provider's, over the attached roots and `extra_roots`
    /// besides, the attached roots and the accounts read once for every provider. Fails as a
    /// source or a provider's driver cannot be read.
    pub(crate) async fn read_every_declaration(
        &self,
        extra_roots: &[PlacedPath],
    ) -> Result<Vec<(ProviderId, McpProviderDeclarations)>, McpInventoryError> {
        let mut context = self.read_context().await?;
        context.extra_roots = extra_roots.to_vec();
        let mut declarations = Vec::new();
        for (provider, driver) in self.sources.providers.drivers() {
            let (rows, unread, _) = self
                .read_resolved_rows(
                    provider,
                    driver.as_ref(),
                    &context,
                    McpProviderReadAsk::declarations(),
                )
                .await?;
            if !unread.roots.is_empty()
                || !unread.accounts.is_empty()
                || !unread.config_files.is_empty()
            {
                return Err(McpInventoryError::IncompleteProvider(provider.clone()));
            }
            declarations.push((
                provider.clone(),
                McpProviderDeclarations {
                    accounts: provider_account_ids(provider, &context)?,
                    declarations: rows
                        .into_iter()
                        .map(|(_key, row)| row.declaration)
                        .collect(),
                    unread,
                },
            ));
        }
        Ok(declarations)
    }

    /// Fills the attribution table from one read per provider of what it loads at each attached
    /// root and the accounts needed for opening a session, with no probe, so a leg that
    /// reports before any list resolves its servers; the status tracker's readings stay as they
    /// are. A provider whose read fails keeps the table as it was, is logged and is recorded as a
    /// failed fill; a failed read of the attached roots or the accounts fills nothing, is logged
    /// and records every provider's fill as failed.
    pub async fn fill_attribution(&self) {
        let context = match self.read_context().await {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the attached roots or the accounts could not be read, so no MCP server name \
                     was attributed"
                );
                for (provider, _driver) in self.sources.providers.drivers() {
                    self.sources.attribution.record_failed_fill(provider);
                }
                return;
            }
        };
        let attached_roots = context.attached_roots();
        join_all(self.sources.providers.drivers().map(|(provider, driver)| {
            let attached_roots = Vec::clone(&attached_roots);
            let context = &context;
            async move {
                let private = self.private_bindings(provider, &attached_roots).await;
                let emulated_local_bindings = match private {
                    Ok(bindings) => bindings,
                    Err(error) => {
                        tracing::warn!(
                            error = &RedactedError::new(&error) as &(dyn Error + 'static),
                            "could not read private MCP bindings for attribution"
                        );
                        self.sources.attribution.record_failed_fill(provider);
                        return;
                    }
                };
                let asks_accounts = self
                    .sources
                    .providers
                    .descriptor(provider)
                    .is_ok_and(|descriptor| descriptor.takes_session_tool_servers);
                let (provider_account_ids, accounts) = if asks_accounts {
                    match provider_account_ids(provider, context) {
                        Ok(accounts) => (accounts, McpAccountsAsked::Asked),
                        Err(error) => {
                            tracing::warn!(
                                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                                "could not read MCP accounts for attribution"
                            );
                            self.sources.attribution.record_failed_fill(provider);
                            return;
                        }
                    }
                } else {
                    (Vec::new(), McpAccountsAsked::NotAsked)
                };
                let request = McpServersReadRequest {
                    attached_roots,
                    provider_account_ids,
                    is_refresh: false,
                    sign_in_check: None,
                    asks_plugin_verdicts: false,
                    plugin_checks: Vec::new(),
                    probe: McpProbeScope::None,
                    emulated_local_bindings,
                };
                let stamp = self.sources.attribution.stamp_read();
                match driver.read_mcp_servers(request).await {
                    Ok(reading) => {
                        self.sources.attribution.replace_provider_loaded(
                            provider,
                            driver.project_mcp_servers().as_deref(),
                            &reading,
                            accounts,
                            stamp,
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            provider = provider.as_str(),
                            "the provider's MCP servers could not be read, so their names resolve \
                             as the last read left them"
                        );
                        self.sources.attribution.record_failed_fill(provider);
                    }
                }
            }
        }))
        .await;
    }

    // One provider's rows for a list: with no probe, or on a refresh the provider's one probe
    // through the gate, a refresh that finds it running reading after it ends without a probe or a
    // refresh of its own, since the running one refreshed what the driver keeps.
    async fn list_provider(
        &self,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
        context: &McpInventoryContext,
        is_refresh: bool,
    ) -> Result<McpProviderRows<McpServerInventoryEntry>, McpInventoryError> {
        let page = McpProviderReadAsk::page();
        if !is_refresh {
            return self
                .read_provider_rows(provider, driver, context, page)
                .await;
        }
        match self.sources.probe_gate.enter(provider) {
            McpMachineProbeTurn::Run(_hold) => {
                let refresh = McpProviderReadAsk::refresh();
                self.read_provider_rows(provider, driver, context, refresh)
                    .await
            }
            McpMachineProbeTurn::Wait(running) => {
                wait_for_machine_probe(running).await;
                self.read_provider_rows(provider, driver, context, page)
                    .await
            }
        }
    }

    /// The attached project whose root is `root`, or `None` where no attached project's is.
    /// Fails as the attached projects cannot be read.
    pub(crate) async fn attached_project_at(
        &self,
        root: &PlacedPath,
    ) -> Result<Option<ProjectId>, McpInventoryError> {
        Ok(self
            .read_attached_projects()
            .await?
            .into_iter()
            .find(|(_project_id, attached)| attached == root)
            .map(|(project_id, _root)| project_id))
    }

    // The attached projects and the accounts, read once for every provider of one read.
    async fn read_context(&self) -> Result<McpInventoryContext, McpInventoryError> {
        let (attached_projects, accounts) = tokio::join!(
            self.read_attached_projects(),
            read_account_homes(&self.sources.reads)
        );
        Ok(McpInventoryContext {
            attached_projects: attached_projects?,
            extra_roots: Vec::new(),
            accounts: accounts.map_err(McpInventoryError::Accounts)?,
        })
    }

    // Each attached project with its root.
    async fn read_attached_projects(
        &self,
    ) -> Result<Vec<(ProjectId, PlacedPath)>, McpInventoryError> {
        self.sources
            .projects
            .read_attached_roots()
            .await
            .map_err(McpInventoryError::Projects)?
            .iter()
            .map(|root| attached_root_path(root).map(|path| (root.project_id, path)))
            .collect::<Result<_, _>>()
            .map_err(McpInventoryError::ProjectRoot)
    }

    /// Reads `provider`'s bindings through `driver` as `ask` asks, for each of the provider's
    /// stored accounts, the store's `local` bindings among those it may probe and the change's row
    /// it carries, where given, laid over what the store keeps; this is the one read a probe
    /// trigger calls. Each row is keyed by its binding. The attribution table takes the provider's
    /// reading unless a later read already replaced it, a refresh then has the driver ask its live
    /// sessions again, each probe reading the driver answers lands in
    /// the status tracker, and, where this read is the newest, the tracker forgets the
    /// probe reading of every binding of the provider the rows no longer hold. Fails with
    /// [`McpInventoryError::AccountId`] where a stored account of the provider has an id that is
    /// not one, and as the driver's read fails; a store that does not answer gives each row the
    /// store-unavailable arm and forgets no probe reading, since without it the emulated `local`
    /// rows are not listed.
    async fn read_provider_rows(
        &self,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
        context: &McpInventoryContext,
        ask: McpProviderReadAsk<'_>,
    ) -> Result<McpProviderRows<McpServerInventoryEntry>, McpInventoryError> {
        let (rows, unread, policies) = self
            .read_resolved_rows(provider, driver, context, ask)
            .await?;
        let sign_in = self
            .sign_ins
            .get()
            .and_then(|(targets, custody)| targets.upgrade().zip(custody.upgrade()));
        let accounts = readable_accounts(&provider_account_ids(provider, context)?, &unread);
        let selected = match (&sign_in, &accounts) {
            (Some((targets, _)), Some(_)) => targets
                .read_provider_account(provider)
                .await
                .map_err(McpInventoryError::SignIns)?,
            (None, Some(_))
                if rows
                    .iter()
                    .any(|(_, row)| row.declaration.managed_account().is_some()) =>
            {
                self.current_account(provider).await?
            }
            _ => None,
        };
        let rows = managed::inventory_rows(
            rows,
            accounts.as_deref().unwrap_or_default(),
            selected.as_ref(),
        );
        let mut sign_ins = if let (Some((targets, custody)), Some(accounts)) = (sign_in, accounts) {
            targets
                .inventory_sign_ins(
                    &custody,
                    provider,
                    &rows,
                    &accounts,
                    selected.as_ref(),
                    &unread,
                )
                .await
                .map_err(McpInventoryError::SignIns)?
        } else {
            HashMap::new()
        };
        let read_at = WireInstant::now();
        let project_switches = driver.project_mcp_servers().is_some();
        let entries = rows
            .into_iter()
            .map(|(key, mut row)| {
                // A call also checks its working folder. The page names only the declaring
                // project for a scoped server. Other providers can name settings files here.
                if project_switches && let Some(root) = declared_root(&row.declaration.binding) {
                    row.declaration.disabled_in.retain(|origin| {
                        !matches!(origin, McpOverrideOrigin::Placed(place) if place != &root)
                    });
                }
                let entry = self.entry(
                    &key,
                    row,
                    context,
                    &read_at,
                    unread.stamp,
                    sign_ins.remove(&key).unwrap_or_default(),
                );
                (key, entry)
            })
            .collect();
        Ok((entries, unread, policies))
    }
}

impl From<McpInventoryError> for HandlerError {
    /// The reply to an inventory failure: a refusal by its code, a driver's read as the driver's
    /// error answers a call, and every other source that could not be read a fault inside the
    /// daemon.
    fn from(error: McpInventoryError) -> Self {
        match error {
            McpInventoryError::Refused(refusal) => Self::Refused(DomainError::from(refusal)),
            McpInventoryError::Driver { source, .. } => Self::from(source),
            McpInventoryError::SignIns(error) => error,
            fault @ (McpInventoryError::IncompleteProvider(_)
            | McpInventoryError::Projects(_)
            | McpInventoryError::ProjectRoot(_)
            | McpInventoryError::Accounts(_)
            | McpInventoryError::AccountId { .. }) => Self::Internal(Box::new(fault)),
        }
    }
}

impl McpInventoryContext {
    fn include(&mut self, root: &PlacedPath) {
        if !self
            .attached_projects
            .iter()
            .any(|(_, place)| place == root)
            && !self.extra_roots.contains(root)
        {
            self.extra_roots.push(root.clone());
        }
    }

    // Every root the drivers read: the attached projects', then the ones the read adds.
    fn attached_roots(&self) -> Vec<PlacedPath> {
        self.attached_projects
            .iter()
            .map(|(_project_id, root)| root)
            .chain(&self.extra_roots)
            .cloned()
            .collect()
    }
}

/// No configured account is different from a failed policy read on every account.
pub(crate) fn readable_accounts(
    accounts: &[ProviderAccountId],
    unread: &McpUnreadConfig,
) -> Option<Vec<ProviderAccountId>> {
    let allowed: Vec<_> = accounts
        .iter()
        .filter(|id| {
            !unread
                .accounts
                .iter()
                .any(|failed| &failed.provider_account_id == *id)
        })
        .cloned()
        .collect();
    (accounts.is_empty() || !allowed.is_empty()).then_some(allowed)
}

// The ids of `provider`'s stored accounts in `context`. Fails with `AccountId` where one's id is
// not an account id.
fn provider_account_ids(
    provider: &ProviderId,
    context: &McpInventoryContext,
) -> Result<Vec<ProviderAccountId>, McpInventoryError> {
    context
        .accounts
        .iter()
        .filter(|account| account.provider == provider.as_str())
        .map(|account| {
            ProviderAccountId::new(account.account_id.clone()).ok_or_else(|| {
                McpInventoryError::AccountId {
                    provider: provider.clone(),
                }
            })
        })
        .collect()
}

// `provider`, whose read failed with `error`, as the list names it, the failure logged.
fn name_failed_provider(
    provider: ProviderId,
    error: &(dyn std::error::Error + 'static),
) -> McpProviderReadFailure {
    tracing::warn!(
        error,
        provider = provider.as_str(),
        "the provider's MCP servers could not be read, so the list names it without its rows"
    );
    McpProviderReadFailure {
        provider,
        cause: read_failure_cause(error),
    }
}

// Why a provider's read failed, as the list names it: the error and its causes, with no
// credential, address query or file path, cut to the cap.
fn read_failure_cause(
    error: &(dyn std::error::Error + 'static),
) -> FreeFormText<ERROR_MESSAGE_MAX_LEN> {
    FreeFormText::new(sanitize_failure_chain(error, ERROR_MESSAGE_MAX_LEN)).unwrap_or_else(
        |_blank| {
            FreeFormText::new("The provider's MCP servers could not be read".to_owned())
                .expect("the fallback is text")
        },
    )
}

/// `text`, a provider's or a driver's words about a failure, as the wire carries a failure reason:
/// with no credential, address query, file path or NUL, cut to its cap; `None` where nothing but
/// whitespace is left.
pub(crate) fn failure_reason_text(text: &str) -> Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>> {
    // A blank text carries no reason; past that, the NUL dropped and the cap kept leave nothing
    // the text check refuses.
    let reason = sanitize_failure_reason(&text.replace('\0', ""), ERROR_MESSAGE_MAX_LEN);
    (!reason.chars().all(is_ecmascript_whitespace)).then(|| {
        FreeFormText::new(reason)
            .expect("a sanitized, NUL-free, non-blank reason within its cap is free text")
    })
}

#[cfg(test)]
mod tests;
