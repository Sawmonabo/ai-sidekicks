//! The driver registry other areas' tests build on. Over the stand-in providers: the shared
//! services every driver's build takes, the first stand-ins answered by the drivers a test hands
//! over, a run bound to the first one, and every stand-in answered by a mock driver. Beside them,
//! an accounts reader answering the current account and every account's folders it holds; the run,
//! session and message ids the drivers' tests mint; and the run queue's intake as a driver tells
//! it.

use crate::driver::ports::PreparedMessage;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::SystemTime;

use futures::FutureExt;
use futures::future::BoxFuture;
use rusqlite::params;
use secrecy::SecretString;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentId};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemNotDeliveredReason};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::caller_process::provider_services::ProviderServiceProcesses;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::Spawner;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_store::credential_store::os::{KEYCHAIN_CALL_TIMEOUT, KeychainTurn};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_workspace::git::process::{GitLimits, GitRunner};
use sidekicks_workspace::git::worktree::staged_changes::StagedChangesWorktrees;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::watch;

use crate::account::errors::ProviderAccountRegistryError;
use crate::background_work::BackgroundWorkForms;
use crate::command::waiting_checks::SystemInputWaitReader;
use crate::command_search::ProviderCommandSearch;
use crate::compaction_wait::PendingCompactionRegistry;
use crate::driver::attachments::{
    AttachmentReadError, AttachmentResolver, ProviderAttachment, ResolvedAttachment,
};
use crate::driver::child_records::UnrecordedChildren;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::{MockProviderDriver, ProviderDriver};
use crate::driver::native_helpers::{HelperServer, PackAgent};
use crate::driver::ports::DriverPorts;
use crate::driver::ports::{
    ContinueGivenBackListener, MessageDispatch, MessageGivenBackListener, MessageReceipt,
    MessageRefusedListener, MessageTakenListener,
};
use crate::driver::registry::ProviderRegistry;
use crate::driver::session_control::{SessionToolServer, SubagentDefinition};
use crate::driver::session_messages::SessionMessageDelivery;
use crate::driver::session_pack::{
    NativeAgentRead, SessionPackSource, SessionPacks, SkillPack, SkillPreparation,
};
use crate::driver::stand_in_providers::{STAND_IN_PROVIDERS, stand_in_registration};
use crate::driver::{
    AccountFoldersError, CurrentProviderAccount, DriverServices, ProviderAccountFolders,
    ProviderAccountReader, ProviderRegistration,
};
use crate::port::session_message_reading_publisher::{
    DeliveryBoundary, DeliveryNotes, NoteSubmission, SessionInboxMessage, SessionInboxRoute,
    SessionMessageReading, SessionMessageReadingPublisher,
};
use crate::process_registry::ProviderProcessRegistry;
use crate::run::posture::ExecutionPostureService;
use crate::runtime_binding::store::{
    RuntimeBindingMove, RuntimeBindingRebind, compose_spawn_config_text,
};
use crate::runtime_binding::test_store::{spawn_config_on, test_provider_account_id};
use crate::runtime_binding::writer::RuntimeBindingWriter;
use crate::spawn_environment::ReservedEnvironmentNames;

/// The statements a test's read pool caches.
const TEST_POOL_STATEMENT_CAPACITY: usize = 16;

/// The most line bytes the test bound lets the shell-line reader parse at once.
const TEST_SHELL_LINE_LIMIT: usize = 1 << 20;

thread_local! {
    // The drivers the next registry this thread builds registers, in the stand-ins' order.
    static NEXT_DRIVERS: RefCell<VecDeque<Arc<dyn ProviderDriver>>> =
        const { RefCell::new(VecDeque::new()) };
}

/// What a test that resolves no attachment, or writes no binding, answers: the daemon's part that
/// serves it is not built in that test.
#[derive(Debug, thiserror::Error)]
#[error("the test serves no {0}")]
struct NotServedInTest(&'static str);

/// An attachment resolver and binding writer that serve nothing.
pub struct NothingServed;

/// What the run queue's intake and the session message readings were told, telling a waiter at
/// each.
#[derive(Default)]
pub struct RecordedQueue {
    /// The messages told taken, in order.
    pub taken: Mutex<Vec<String>>,
    /// The messages told refused, each with why, in order.
    pub refused: Mutex<Vec<(String, QueueItemNotDeliveredReason)>>,
    /// The messages told given back, in order.
    pub given_back: Mutex<Vec<String>>,
    /// The leads whose continue was told given back, in order.
    pub continues_given_back: Mutex<Vec<RunId>>,
    /// The exact hands a late provider receipt confirmed.
    pub continues_taken: Mutex<Vec<(SessionId, RunId, RuntimeBindingId)>>,
    /// The session message readings published, in order.
    pub readings: Mutex<Vec<SessionMessageReading>>,
    /// Tells a waiter at each.
    pub changed: Notify,
}

impl RuntimeBindingWriter for NothingServed {
    fn rebind(
        &self,
        _rebind: RuntimeBindingRebind,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err(NotServedInTest("runtime binding").into()) }.boxed()
    }

    fn keep_recovery_data(
        &self,
        _binding_id: RuntimeBindingId,
        _runtime_metadata: Map<String, Value>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err(NotServedInTest("runtime binding").into()) }.boxed()
    }

    fn move_account(
        &self,
        _bindings: RuntimeBindingMove,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAccountId>, Box<dyn Error + Send + Sync>>> {
        async { Err(NotServedInTest("runtime binding").into()) }.boxed()
    }

    fn replace_tool_servers(
        &self,
        _run_id: RunId,
        _tool_servers: Vec<SessionToolServer>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err(NotServedInTest("runtime binding").into()) }.boxed()
    }
}

impl AttachmentResolver for NothingServed {
    fn resolve_attachments(
        &self,
        _session_id: SessionId,
        _artifact_ids: Vec<ArtifactId>,
    ) -> BoxFuture<'_, Result<Vec<ProviderAttachment>, AttachmentReadError>> {
        async {
            Err(AttachmentReadError::Failed(
                NotServedInTest("attachment").into(),
            ))
        }
        .boxed()
    }

    fn read_inline<'a>(
        &'a self,
        _session_id: SessionId,
        _file: &'a ResolvedAttachment,
    ) -> BoxFuture<'a, Result<Vec<u8>, AttachmentReadError>> {
        async {
            Err(AttachmentReadError::Failed(
                NotServedInTest("inline attachment").into(),
            ))
        }
        .boxed()
    }
}

/// An accounts reader answering every provider's current account as it holds it, every account's
/// sign-in kind as the test sets it, and every account's folders as the one folder it may hold,
/// which is both an account's configuration and credential folder; it reads no credential
/// generation and answers no sealed token.
pub struct TestProviderAccounts {
    current: CurrentProviderAccount,
    folder: Option<PathBuf>,
    sign_in_kind: Mutex<TestSignInKind>,
}

// Every account's sign-in kind as the test set it, or that the test removed the accounts.
#[derive(Clone, Copy)]
enum TestSignInKind {
    Registered(Option<ProviderAuthMode>),
    Removed,
}

impl TestProviderAccounts {
    /// Accounts answering `current`, each registered with no sign-in kind read and no folders.
    pub fn new(current: CurrentProviderAccount) -> Self {
        Self::holding_folder(current, None)
    }

    /// Accounts answering `current`, each registered with no sign-in kind read, whose folders are
    /// both `folder`; `None` answers that no account has folders.
    pub fn holding_folder(current: CurrentProviderAccount, folder: Option<PathBuf>) -> Self {
        Self {
            current,
            folder,
            sign_in_kind: Mutex::new(TestSignInKind::Registered(None)),
        }
    }

    /// Answers `sign_in_kind` as every account's kind from now on.
    pub fn set_sign_in_kind(&self, sign_in_kind: Option<ProviderAuthMode>) {
        *lock(&self.sign_in_kind) = TestSignInKind::Registered(sign_in_kind);
    }

    /// Answers every account's kind read as an account not registered from now on.
    pub fn remove_accounts(&self) {
        *lock(&self.sign_in_kind) = TestSignInKind::Removed;
    }

    /// The folders it answers for every account, `None` where it holds no folder.
    pub fn account_folders(&self) -> Option<ProviderAccountFolders> {
        self.folder.clone().map(|folder| ProviderAccountFolders {
            identity: None,
            configuration_folder: folder.clone(),
            credential_store_folder: folder,
        })
    }
}

impl ProviderAccountReader for TestProviderAccounts {
    fn resolve_account_folders(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<ProviderAccountFolders, AccountFoldersError>> {
        let account_folders = self.account_folders().ok_or(AccountFoldersError::NotFound);
        async move { account_folders }.boxed()
    }

    fn current_account(
        &self,
        _provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CurrentProviderAccount, Box<dyn Error + Send + Sync>>> {
        let current = self.current.clone();
        async move { Ok(current) }.boxed()
    }

    fn read_credential_generation(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<CredentialGeneration, Box<dyn Error + Send + Sync>>> {
        async { Err(NotServedInTest("credential generation").into()) }.boxed()
    }

    fn read_observed_auth_mode(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAuthMode>, Box<dyn Error + Send + Sync>>> {
        let sign_in_kind = *lock(&self.sign_in_kind);
        async move {
            match sign_in_kind {
                TestSignInKind::Registered(sign_in_kind) => Ok(sign_in_kind),
                TestSignInKind::Removed => Err(ProviderAccountRegistryError::NotFound.into()),
            }
        }
        .boxed()
    }

    fn read_sealed_token(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<SecretString>, Box<dyn Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }
}

/// A registration holding [`TestProviderAccounts`] answering `current` and no account's folders.
pub fn registered_test_accounts(
    current: CurrentProviderAccount,
) -> Arc<PortRegistration<Arc<dyn ProviderAccountReader>>> {
    let provider_accounts = PortRegistration::new("provider accounts");
    provider_accounts
        .register(Arc::new(TestProviderAccounts::new(current)) as Arc<dyn ProviderAccountReader>)
        .expect("a new registration takes its port");
    Arc::new(provider_accounts)
}

/// Registers a test inventory that is independent of a live database and provider build.
pub fn register_test_pack(port: &SessionPacks, pack: SkillPack) {
    port.register(Arc::new(TestPack(Arc::new(pack))))
        .expect("the test registers one inventory");
}

struct TestPack(Arc<SkillPack>);

impl SessionPackSource for TestPack {
    fn select_skills(
        &self,
        _session_id: SessionId,
        _provider: ProviderId,
    ) -> BoxFuture<'_, Result<SkillPreparation<'_>, DriverError>> {
        let prepare: SkillPreparation<'_> = std::future::ready(Ok(Arc::clone(&self.0))).boxed();
        std::future::ready(Ok(prepare)).boxed()
    }

    fn agents(
        &self,
        _session_id: SessionId,
        _provider: ProviderId,
    ) -> BoxFuture<'_, Result<Vec<PackAgent>, DriverError>> {
        std::future::ready(Ok(Vec::new())).boxed()
    }

    fn published_role_name(
        &self,
        _provider: &ProviderId,
        _definition_id: AgentDefinitionId,
        _revision: &WireInstant,
    ) -> Option<String> {
        None
    }

    fn role_servers(
        &self,
        _session_id: SessionId,
        _provider: ProviderId,
        _definition_id: AgentDefinitionId,
        _revision: String,
    ) -> BoxFuture<'_, Result<Vec<HelperServer>, DriverError>> {
        std::future::ready(Err(DriverError::Internal(
            "The test pack has no private agent files.".into(),
        )))
        .boxed()
    }

    fn native_agents(
        &self,
        _session_id: SessionId,
        _binding: ProviderCommandBinding,
        _working_folder: PathBuf,
        _purpose: NativeAgentRead,
    ) -> BoxFuture<'_, Result<Vec<SubagentDefinition>, DriverError>> {
        std::future::ready(Ok(Vec::new())).boxed()
    }

    fn plugins_installed(&self) {}

    fn skills_changed(&self) {}
}

/// The shared services every driver's build takes, with every port unregistered, the spawn
/// contexts among them, no attachment or binding rebind served, no child recorded, the read pool
/// on a database no test opens, every folder under a relative one that no test makes, the reserved
/// names and background work of the stand-in providers, and a set of held provider services of its
/// own, which a test reads through its field, and a scheduler on a test wall clock set to the
/// present and never moved, so no job a driver sets for an instant falls due. Called on a tokio
/// runtime, which the spawner thread and the scheduler start on.
pub fn test_driver_services() -> DriverServices {
    let spawner = Spawner::new(Handle::current()).expect("the spawner thread starts");
    let folder = PathBuf::from("driver-services");
    let base_environment = sidekicks_platforms::LoginEnvironment::fixed([]);
    let clock = Arc::new(TestWallClock::default());
    clock.set_now(SystemTime::now());
    DriverServices {
        spawner: spawner.clone(),
        data_folder: folder.join("data"),
        provider_scratch_folder: folder.join("scratch"),
        home_folder: folder.join("home"),
        pool: Arc::new(DatabaseReadPool::new(
            folder.join("database.sqlite"),
            TEST_POOL_STATEMENT_CAPACITY,
        )),
        attachments: Arc::new(NothingServed),
        staged_changes: StagedChangesWorktrees::new(
            &folder.join("worktrees"),
            GitRunner::new(spawner.clone(), base_environment.clone(), GitLimits::DAEMON),
        ),
        execution_postures: Arc::new(ExecutionPostureService::new(
            &folder.join("home"),
            folder.join("session-token"),
        )),
        base_environment,
        reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(STAND_IN_PROVIDERS)),
        command_search: Arc::new(ProviderCommandSearch::new(
            spawner.clone(),
            folder.join("data"),
        )),
        pending_compactions: PendingCompactionRegistry::default(),
        processes: Arc::new(ProviderProcessRegistry::default()),
        child_records: Arc::new(UnrecordedChildren),
        provider_services: Arc::new(ProviderServiceProcesses::default()),
        runtime_bindings: Arc::new(NothingServed),
        shell_lines: Arc::new(ShellLineReadingBound::new(TEST_SHELL_LINE_LIMIT)),
        background_work: Arc::new(BackgroundWorkForms::of_providers(STAND_IN_PROVIDERS)),
        scheduler: Arc::new(Scheduler::start(clock, None, watch::channel(0).1)),
        dispatches_hook_mode: false,
        caller_processes: Arc::new(
            ProcessTableReader::for_this_program().expect("this program's reader builds"),
        ),
        input_waits: Arc::new(SystemInputWaitReader { spawner }),
        keychain_turn: KeychainTurn::new(KEYCHAIN_CALL_TIMEOUT),
        ports: Arc::new(DriverPorts::new()),
    }
}

// Hands the registry the next driver the test queued.
fn take_next_driver(_services: &DriverServices) -> Arc<dyn ProviderDriver> {
    NEXT_DRIVERS
        .with_borrow_mut(VecDeque::pop_front)
        .expect("the registry is built right after its drivers are queued")
}

/// The first stand-in provider, the one [`registry_of_first_provider`] registers; unlike the
/// registry's own test provider, the stand-ins' table holds it.
pub fn first_provider() -> ProviderId {
    STAND_IN_PROVIDERS[0].provider_id()
}

/// The second stand-in provider, the one [`registry_of_first_providers`] registers after the first
/// when it is handed two drivers.
pub fn second_provider() -> ProviderId {
    STAND_IN_PROVIDERS[1].provider_id()
}

/// A registry holding only the first stand-in provider, answered by `driver`. Called on a tokio
/// runtime, which the spawner thread is started on.
pub fn registry_of_first_provider(driver: Arc<dyn ProviderDriver>) -> ProviderRegistry {
    registry_of_first_providers(vec![driver])
}

/// A registry holding the first stand-in providers in their order, one for each of `drivers`, each
/// answered by its driver. Called on a tokio runtime, which the spawner thread is started on.
pub fn registry_of_first_providers(drivers: Vec<Arc<dyn ProviderDriver>>) -> ProviderRegistry {
    let services = test_driver_services();
    ProviderRegistry::register_from(&registrations_of_first_providers(drivers), &services)
}

/// The first stand-in providers in their order, one for each of `drivers`, each built as its
/// driver; the registry is built from it next, on the same thread.
pub fn registrations_of_first_providers(
    drivers: Vec<Arc<dyn ProviderDriver>>,
) -> Vec<ProviderRegistration> {
    let table = STAND_IN_PROVIDERS[..drivers.len()]
        .iter()
        .map(|&descriptor| stand_in_registration(descriptor, take_next_driver))
        .collect();
    NEXT_DRIVERS.with_borrow_mut(|next| *next = drivers.into());
    table
}

/// Every stand-in provider in its order, each built as a mock driver with no expectations, so any
/// call to one fails the test.
pub fn registrations_of_mock_drivers() -> Vec<ProviderRegistration> {
    STAND_IN_PROVIDERS
        .iter()
        .map(|&descriptor| {
            stand_in_registration(descriptor, |_| Arc::new(MockProviderDriver::new()))
        })
        .collect()
}

/// Binds `run_id` in `database` to the first stand-in provider, as a live runtime binding does,
/// so a test may bind several runs, and answers the binding's id.
pub fn bind_run_to_first_provider(database: &TestDatabase, run_id: RunId) -> RuntimeBindingId {
    let binding_id = mint_uuid_v7().to_string();
    let spawn_config = compose_spawn_config_text(
        &spawn_config_on(test_provider_account_id()),
        &database.path().with_file_name("provider").to_string_lossy(),
    );
    database
        .reader()
        .execute(
            "INSERT INTO runtime_bindings (id, run_id, provider_name, contract_version,
               cli_version_raw, spawn_config, created_at, updated_at)
             VALUES (?1, ?2, ?3, '1.0.0', '1.0.0', ?4, '', '')",
            params![
                binding_id.as_str(),
                run_id.text().as_str(),
                STAND_IN_PROVIDERS[0].id,
                spawn_config
            ],
        )
        .expect("the test binds the run to its provider");
    RuntimeBindingId::new(binding_id).expect("a minted UUID is a binding id")
}

/// A minted agent id.
pub fn new_agent_id() -> AgentId {
    AgentId::new(&mint_uuid_v7().to_string()).expect("a minted UUID is an agent id")
}

/// A minted run id.
pub fn new_run_id() -> RunId {
    RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id")
}

/// A minted session id.
pub fn new_session_id() -> SessionId {
    SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id")
}

/// One fixed session id, for a test that names its session in several places.
pub fn fixed_session_id() -> SessionId {
    SessionId::new("0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5d").expect("a valid session id")
}

/// A minted id of a queued message.
pub fn new_message_id() -> QueueItemId {
    QueueItemId::new(&mint_uuid_v7().to_string()).expect("a minted UUID is a queue item id")
}

impl MessageTakenListener for RecordedQueue {
    fn on_tool_boundary(&self, _boundary: crate::driver::run_control::RunToolBoundary) {}

    fn message_taken(&self, _session_id: SessionId, message_id: &str, _run_id: RunId) {
        lock(&self.taken).push(message_id.to_owned());
        self.changed.notify_one();
    }

    fn helper_hand(
        self: Arc<Self>,
        session_id: SessionId,
        _run_id: RunId,
        item_id: QueueItemId,
    ) -> Result<crate::driver::native_helpers::HelperHand, DriverError> {
        Ok(crate::driver::native_helpers::HelperHand {
            grant: None,
            claim: Box::new(|| true),
            settle: Box::new(move |receipt| {
                if let MessageReceipt::Taken(run_id) = receipt {
                    self.message_taken(session_id, &item_id.to_string(), run_id);
                }
            }),
        })
    }

    fn prepare_message(
        &self,
        _session_id: SessionId,
        item_id: QueueItemId,
    ) -> BoxFuture<'_, Result<PreparedMessage, DriverError>> {
        Box::pin(std::future::ready(Ok(PreparedMessage {
            dispatch: MessageDispatch {
                item_id,
                provider_id: item_id,
            },
            grant: None,
        })))
    }

    fn prepare_input(
        &self,
        _session_id: SessionId,
        _items: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<Vec<crate::driver::callback_tool::BridgeGrant>, DriverError>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn written_messages(
        &self,
        _session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<Vec<MessageDispatch>, DriverError>> {
        let messages = items
            .into_iter()
            .map(|item_id| MessageDispatch {
                item_id,
                provider_id: item_id,
            })
            .collect();
        Box::pin(std::future::ready(Ok(messages)))
    }

    fn message_receipt(
        &self,
        session_id: SessionId,
        message: MessageDispatch,
        receipt: MessageReceipt,
    ) {
        if let MessageReceipt::Taken(run_id) = receipt {
            self.message_taken(session_id, message.item_id.text().as_str(), run_id);
        }
    }
}

impl MessageRefusedListener for RecordedQueue {
    fn message_refused(
        &self,
        _session_id: SessionId,
        message_id: &str,
        reason: QueueItemNotDeliveredReason,
    ) {
        lock(&self.refused).push((message_id.to_owned(), reason));
        self.changed.notify_one();
    }
}

impl MessageGivenBackListener for RecordedQueue {
    fn message_given_back(&self, _session_id: SessionId, message_id: &str) {
        lock(&self.given_back).push(message_id.to_owned());
        self.changed.notify_one();
    }
}

impl SessionMessageReadingPublisher for RecordedQueue {
    fn held_reminder(
        &self,
        _: SessionId,
        _: QueueItemId,
    ) -> BoxFuture<'_, Result<Option<SessionMessageDelivery>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn verify_webhook(
        &self,
        _: crate::port::session_message_reading_publisher::WebhookHandoff,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        Box::pin(async { Ok(false) })
    }

    fn route_inbox(
        &self,
        _: SessionId,
        _: Option<SessionInboxMessage>,
    ) -> BoxFuture<'_, Result<SessionInboxRoute, DriverError>> {
        Box::pin(async { Ok(SessionInboxRoute::Forward) })
    }

    fn has_notes(&self, _session_id: SessionId, _: DeliveryBoundary) -> bool {
        false
    }

    fn take_notes(
        &self,
        _session_id: SessionId,
        _: NoteSubmission,
    ) -> BoxFuture<'_, Result<Option<DeliveryNotes<'_>>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn publish(&self, reading: SessionMessageReading) {
        lock(&self.readings).push(reading);
        self.changed.notify_one();
    }
}

impl ContinueGivenBackListener for RecordedQueue {
    fn continue_taken(&self, session_id: SessionId, lead_run_id: RunId, hand: &RuntimeBindingId) {
        lock(&self.continues_taken).push((session_id, lead_run_id, hand.clone()));
        self.changed.notify_one();
    }

    fn continue_given_back(
        &self,
        _session_id: SessionId,
        lead_run_id: RunId,
        _hand: &RuntimeBindingId,
    ) {
        lock(&self.continues_given_back).push(lead_run_id);
        self.changed.notify_one();
    }
}
