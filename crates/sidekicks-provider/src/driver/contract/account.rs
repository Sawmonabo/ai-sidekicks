//! The account legs every provider driver carries out for the account plane: each of a provider's
//! own acts on one account's home, named for the act, so the plane reads one object per provider
//! and never branches on which provider it is.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::methods::ProviderSignOutOutcome;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_ACCOUNT_EMAIL_MAX_LEN, PROVIDER_ACCOUNT_ORG_ID_MAX_LEN,
    PROVIDER_ACCOUNT_ORG_NAME_MAX_LEN, PROVIDER_ACCOUNT_PLAN_MAX_LEN,
    PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountHealthState, ProviderAccountId,
    ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, PROVIDER_SIGN_IN_USER_CODE_MAX_LEN,
    PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN, ProviderSignInArm,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_platforms::{DirectoryIdentity, KeychainSignIn};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::account::credential_home::CredentialHome;
use crate::account::registry::{HealthObservation, ProviderAccountRegistry, RegisteredAccount};
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::error::DriverError;
use crate::port::usage_sink::{ProviderQuotaWindow, QuotaCoverage, QuotaFiling};
use crate::wsl::{GuestDispatch, GuestHome};

pub mod usage_actions;
mod window_turn;
pub use window_turn::WindowTurnReceipt;

/// A provider's own acts on one account's home, each run in the home the caller names and no
/// other.
pub trait ProviderAccountLegs: Send + Sync {
    /// Sign out only this home. Mark dispatch and the provider's answer before further awaits
    /// so a timeout or failed final check cannot hide a credential change. Report any failure.
    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>>;

    /// Stops services using the account's login and discards cached sign-in state.
    /// Fails if a stop task ends prematurely.
    fn forget_account(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Removes what a move of the provider's sign-ins between the keychain and files, stopped
    /// mid-write, left beside each of `registry`'s accounts, as the daemon's start does before any
    /// move can run; nothing for a provider with no such move. Answers each leftover that could
    /// not be removed, for the caller to log. Fails as the accounts cannot be listed or the sweep
    /// ended without an answer.
    fn remove_sign_in_move_leftovers<'call>(
        &'call self,
        registry: &'call ProviderAccountRegistry,
    ) -> BoxFuture<'call, Result<Vec<io::Error>, DriverError>>;

    /// Joins each lasting process a stopped daemon left running for the provider's accounts in
    /// `registry` and its switching home, so this daemon owns it from its start, and clears each
    /// record whose process ended, launching nothing; one pass the daemon's start runs, nothing for
    /// a provider that keeps no lasting process. Answers each home that could not be joined, for
    /// the caller to log. Fails as the accounts cannot be listed.
    #[expect(
        unused_variables,
        reason = "the default keeps no lasting process, so it reads no account"
    )]
    fn join_kept_services<'call>(
        &'call self,
        registry: &'call ProviderAccountRegistry,
    ) -> BoxFuture<'call, Result<Vec<DriverError>, DriverError>> {
        async { Ok(Vec::new()) }.boxed()
    }

    /// These legs as the provider's limits read, which the background observer runs; `None` for a
    /// provider with no limits read, whose accounts are then never observed.
    fn observe_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderObserveLegs>>;

    /// Earned usage resets and workspace notices where the provider supports them.
    fn usage_action_legs(&self) -> Option<&dyn usage_actions::ProviderUsageActionLegs> {
        None
    }

    /// These legs as the provider's memory import, which `provider.account.memory.import` runs;
    /// `None` for a provider that keeps no memory of the person's own.
    fn memory_import_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderMemoryImportLegs>>;

    /// These legs as the provider's move of its running sessions onto another account, which
    /// `provider.account.current.update` runs; `None` for a provider whose sessions never run on an
    /// account of the plane's.
    fn switch_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSwitchLegs>>;

    /// These legs as the provider's throwaway turn that starts an account's closed windows, which
    /// the background observer runs; `None` for a provider with no such turn, whose windows are
    /// then never started.
    fn window_turn_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderWindowTurnLegs>>;

    /// These legs as the provider's read of a pasted token's limits by a throwaway turn, which the
    /// background observer runs in place of the limits read; `None` for a provider whose pasted
    /// token reads its limits as any sign-in does, or that takes no pasted token.
    fn token_limits_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenLimitsLegs>>;

    /// These legs as the provider's interactive sign-in, which the sign-in broker runs; `None` for
    /// a provider with no sign-in of its own here, whose sign-ins the broker refuses as
    /// unsupported.
    fn sign_in_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSignInLegs>>;

    /// These legs as the provider's status read of a pasted token, which the token custody runs
    /// at each registration and re-supply; `None` for a provider that takes no pasted token, whose
    /// token registrations the custody refuses.
    fn token_status_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenStatusLegs>>;

    /// The setup of each registered account's home at startup and on project changes, or `None`
    /// for a provider whose homes need no setup.
    fn home_setup_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderHomeSetupLegs>> {
        None
    }
}

/// Evidence retained by the caller even when it has to drop the provider's sign-out.
#[derive(Default)]
pub enum ProviderSignOutProgress {
    /// The provider has not received the command.
    #[default]
    Preparing,
    /// The command may have changed the login, but its result is unknown.
    InFlight,
    /// The provider confirmed the login is gone.
    Confirmed,
    /// The provider declined the request or dispatch definitively failed.
    Refused,
}

/// Keep the right to dispatch a native login or logout only while the caller is waiting.
/// A send that wins the race with cancellation means the command may have run.
pub struct NativeAccountDispatch<'call> {
    progress: NativeProgress<'call>,
    started: oneshot::Receiver<()>,
}

enum NativeProgress<'call> {
    SignIn(&'call mut ProviderSignInStart),
    SignOut(&'call mut ProviderSignOutProgress),
}

impl<'call> NativeAccountDispatch<'call> {
    fn new(progress: NativeProgress<'call>) -> (Self, oneshot::Sender<()>) {
        let (sender, started) = oneshot::channel();
        (Self { progress, started }, sender)
    }
}

impl Drop for NativeAccountDispatch<'_> {
    fn drop(&mut self) {
        self.started.close();
        if self.started.try_recv().is_ok() {
            match &mut self.progress {
                NativeProgress::SignIn(start) => start.progress = SignInProgress::Launched,
                NativeProgress::SignOut(progress) => progress.started(),
            }
        }
    }
}

impl ProviderSignOutProgress {
    /// Hold the receipt across the spawner wait. Send after the final checks, immediately
    /// before spawning, and abort the launch if the receipt has already closed.
    pub fn native_dispatch(&mut self) -> (NativeAccountDispatch<'_>, oneshot::Sender<()>) {
        NativeAccountDispatch::new(NativeProgress::SignOut(self))
    }

    /// Record the guest's command handoff or its explicit refusal to launch.
    pub fn guest_dispatch(&mut self, dispatch: GuestDispatch) {
        match dispatch {
            GuestDispatch::Sent => self.started(),
            GuestDispatch::Refused => self.refused(),
        }
    }

    /// The receipt available when a sign-out fails or its caller stops waiting.
    pub(crate) fn outcome(self) -> ProviderSignOutOutcome {
        match self {
            Self::Preparing | Self::Refused => ProviderSignOutOutcome::Unchanged,
            Self::InFlight => ProviderSignOutOutcome::Uncertain,
            Self::Confirmed => ProviderSignOutOutcome::Confirmed,
        }
    }

    /// Record the point at which the provider may act on the login.
    pub fn started(&mut self) {
        *self = Self::InFlight;
    }

    /// Keep the receipt even if verifying the home or retiring a service later fails.
    pub fn confirmed(&mut self) {
        *self = Self::Confirmed;
    }

    /// Leave the existing login intact only for a definite refusal.
    pub fn refused(&mut self) {
        *self = Self::Refused;
    }
}

/// A provider's setup of one account's home, so the home holds what the provider's processes read
/// there before any starts on it.
pub trait ProviderHomeSetupLegs: Send + Sync {
    /// Sets up only this registered account's own home. Fails if it cannot be verified or set up.
    fn set_up_home<'call>(
        &'call self,
        account: &'call RegisteredAccount,
    ) -> BoxFuture<'call, Result<(), DriverError>>;

    /// Applies changes to the attached projects in this account's folder. Fails if the
    /// provider cannot read or update its project trust.
    fn sync_project_trust<'call>(
        &'call self,
        account: &'call RegisteredAccount,
    ) -> BoxFuture<'call, Result<(), DriverError>>;
}

/// A provider's own acts on one account's home that the daemon program's helper modes run, with no
/// daemon serving, no driver and no database pool.
pub trait HelperModeAccountLegs: Send + Sync {
    /// The keychain item and the file the sign-in of the account in `folders` moves between, where
    /// the provider keeps it in the login keychain; `None` where it keeps it in a file already.
    /// Fails with [`DriverError::Internal`] when the names cannot be composed.
    fn keychain_sign_in(
        &self,
        folders: &ProviderAccountFolders,
    ) -> Result<Option<KeychainSignIn>, DriverError>;

    /// Signs `provider_account_id`'s account out through the provider's own sign-out, run by a
    /// short-lived process of its own in `folders` and no other home; the folders stay. Has no
    /// bound of its own, the caller bounds it. Fails with the driver's error when the sign-out
    /// could not run or ended in a failure. Record dispatch and confirmation before cleanup.
    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>>;
}

/// The broker can cancel startup before a challenge exists. Once the provider may
/// have accessed the home, even a failed start needs provider-side cleanup.
pub struct ProviderSignInStart {
    /// Stop preparing the sign-in and release any provider resources.
    pub cancellation: CancellationToken,
    /// How far the provider got if the challenge could not be returned.
    pub(crate) progress: SignInProgress,
    /// A provider may still own a callback after an uncertain opening.
    pub(crate) settlement: Option<BoxFuture<'static, io::Result<()>>>,
}

/// The provider may finish even before a usable challenge arrives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignInProgress {
    /// The provider has had no access to the home.
    Preparing,
    /// A launch may have touched this home.
    Launched,
    /// The provider may have saved credentials even though the opening failed.
    Finished,
}

impl ProviderSignInStart {
    /// Begin before the provider has access to the selected home.
    pub fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            progress: SignInProgress::Preparing,
            settlement: None,
        }
    }

    /// Record the handoff just before launching the provider. Fails if the caller
    /// has already left, in which case the provider must stay stopped.
    pub fn launch(&mut self) -> Result<(), DriverError> {
        if self.cancellation.is_cancelled() {
            return Err(DriverError::Internal(
                io::Error::from(io::ErrorKind::Interrupted).into(),
            ));
        }
        self.progress = SignInProgress::Launched;
        Ok(())
    }

    /// Send after the final checks and before spawning. A closed receipt refuses the start.
    pub fn native_dispatch(&mut self) -> (NativeAccountDispatch<'_>, oneshot::Sender<()>) {
        NativeAccountDispatch::new(NativeProgress::SignIn(self))
    }

    /// Retract a handoff only when the spawner confirmed the command never ran.
    pub fn native_spawn_refused(&mut self) {
        self.progress = SignInProgress::Preparing;
    }

    /// Only a complete request can start a guest login. A prelaunch refusal rules it out.
    pub fn guest_dispatch(&mut self, dispatch: GuestDispatch) {
        self.progress = match dispatch {
            GuestDispatch::Sent => SignInProgress::Launched,
            GuestDispatch::Refused => SignInProgress::Preparing,
        };
    }

    /// Whether a launch error could have left a provider writing to the home.
    pub fn may_have_launched(&self) -> bool {
        self.progress != SignInProgress::Preparing
    }

    /// Retain a successful or unconfirmed login for the broker after a failed opening.
    pub fn finished_before_opening(&mut self) {
        self.progress = SignInProgress::Finished;
    }

    /// Invalidate the old identity without a completed login. Keep the account and
    /// browser reservations through bounded cleanup. An error means the broker
    /// must retain ownership because a writer may still be alive.
    pub fn settle_before_release(&mut self, settlement: BoxFuture<'static, io::Result<()>>) {
        self.settlement = Some(settlement);
    }
}

/// A provider's own interactive sign-in, run in one account's home: the flow's start, and the
/// status read that names who signed in once the flow has ended.
pub trait ProviderSignInLegs: Send + Sync {
    /// Starts the provider's own sign-in for `provider_account_id` in `home` and no other, on
    /// `arm`. Return a handle once the challenge is ready or the driver's error on failure.
    /// Record [`ProviderSignInStart::launch`] or the process dispatch when exposing the home.
    /// A launch can require cleanup even if no challenge arrived. If the provider finished first,
    /// retain the result and call [`ProviderSignInStart::finished_before_opening`] before
    /// returning an opening error. Settle or return the handle even on cancellation.
    fn start_sign_in<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        home: CredentialHome,
        arm: ProviderSignInArm,
        start: &'call mut ProviderSignInStart,
    ) -> BoxFuture<'call, Result<ProviderSignInHandle, DriverError>>;

    /// Consume one completed result. With a verified home, return who signed in and
    /// how. Without it, release the result without asking the provider to read any
    /// account. Fails if a requested status cannot be obtained.
    fn finish_sign_in(
        &self,
        provider_account_id: ProviderAccountId,
        home: Option<CredentialHome>,
    ) -> BoxFuture<'_, Result<Option<ProviderSignInObservation>, DriverError>>;
}

/// A started sign-in as the provider's flow reported it, parsed into typed fields and never a line
/// of its stream: the address and code the person needs, the attempt's bound, each moment the
/// flow waits for the code its sign-in page shows, the flow's input and its end.
pub struct ProviderSignInHandle {
    /// Where the person finishes the flow, checked against the provider's own address.
    pub verification_uri: HttpsAddress<PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN>,
    /// The device code the person types at the address, on a device-code flow.
    pub user_code: Option<FreeFormText<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>>,
    /// Where the provider bounds the attempt, in the future and within its ceiling, else `None`.
    pub expires_at: Option<WireInstant>,
    /// Whether the provider opened the address in a browser itself, so the client opens none.
    pub is_browser_opened_by_provider: bool,
    /// One item each time the flow waits for a pasted code, read from its prompt and carrying
    /// none of the prompt's text; empty on a flow that never asks.
    pub code_prompts: BoxStream<'static, ()>,
    /// The flow's input and its cancel.
    pub input: Box<dyn ProviderSignInInput>,
    /// The flow's end. A lost completion signal cannot prove cancellation.
    pub completion: BoxFuture<'static, ProviderSignInEnd>,
}

/// The input of one running sign-in flow: the sink for the code its sign-in page shows, and its
/// cancel.
pub trait ProviderSignInInput: Send + Sync {
    /// Writes `code` to this flow's own input and nowhere else; the code is never logged. Fails
    /// with the driver's error where the flow no longer takes input.
    fn write_code(
        &self,
        code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Ends this flow through the provider's own cancel, freeing its sign-in slot; the flow's
    /// completion then answers canceled. Answers `NotFound` for a flow that had already ended on
    /// its own, whose completion says how. Fails with the driver's error where the cancel could
    /// not be sent.
    fn cancel(&self) -> BoxFuture<'_, Result<SignInAttemptCancelStatus, DriverError>>;
}

/// How the provider's own sign-in flow ended, before any observation of the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderSignInEnd {
    /// The provider reported its flow finished.
    Finished,
    /// The provider may have changed credentials but never confirmed the outcome.
    Unconfirmed {
        /// Whether the provider can rule out any further writes from this attempt.
        stopped: bool,
    },
    /// The flow failed or its process ended without finishing.
    Failed {
        /// Why, in the provider's own words where it reported any, bounded; `None` where it
        /// reported none.
        reason: Option<FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>>,
    },
    /// The attempt outlived its bound.
    Expired,
    /// The flow was canceled.
    Canceled,
}

/// The status read after a sign-in ended: the account's health as observed, whether the provider
/// named the account that signed in, and the kind of sign-in its status read reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSignInObservation {
    /// The account's health.
    pub health: HealthObservation,
    /// Whether the provider reported who signed in.
    pub is_account_named: bool,
    /// The kind of sign-in the provider's status read reports; `None` where it reports none.
    pub observed_auth_mode: Option<ProviderAuthMode>,
    /// The identity reported at sign-in, so the account can be listed before a limits read.
    pub identity: ObservedAccountIdentity,
    /// When the provider expects this login to end, independent of access-token refreshes.
    pub sign_in_needed_at_estimate: Option<WireInstant>,
}

/// A provider's legs for a pasted token or API key: the status read that observes whether the
/// provider accepts it, run once per registration and once per re-supply, and the hand-over of a
/// re-supplied one to the account's processes running on the one before it.
pub trait ProviderTokenStatusLegs: Send + Sync {
    /// The signed-in mode the provider's own status read reports for `token` on
    /// `provider_account_id`'s account, run in a folder made for the read with the token handed to
    /// that one child on the provider's documented channel, so no file in the account's home
    /// `folders` changes; `None` when it reports no signed-in mode. Has no bound of its own, the
    /// caller bounds it. Fails with the driver's error when the read could not run.
    fn read_token_status<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
    ) -> BoxFuture<'call, Result<Option<ProviderAuthMode>, DriverError>>;

    /// Hands `token`, just sealed in place of the earlier one of `provider_account_id`'s account,
    /// whose home is `folders`, to the account's processes running now, which took the earlier one
    /// at their start; a process that starts later reads the sealed one itself. Fails with the
    /// driver's error when a running process could not be handed it.
    fn hand_resupplied_token<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), DriverError>>;
}

/// What one limits read of an account's home answered, as the account plane stores it: each arm
/// names what the provider said, never which provider said it.
#[derive(Clone, Debug, PartialEq)]
pub enum ProviderObservation {
    /// The provider answered with the account's limits.
    Figures(ProviderAccountFigures),
    /// The provider refused or throttled the read in its answer, so its last figures stand.
    RefusedInBand,
    /// The provider refused the read in its answer after refusing the account's sign-in on the
    /// way to it, which cannot tell a sign-in revoked early from a throttle.
    SignInRefusedBeforeAnswer,
    /// The provider answered that the account's sign-in is gone.
    SignInGone {
        /// The provider's refusal after removing codes, addresses and credentials, if it gave one.
        reason: Option<FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>>,
    },
    /// The answer is outside what this read judges for the account, as a pasted token's scope,
    /// which another read takes.
    OutOfScope,
    /// The provider answered with neither the account's limits nor a judgment of its sign-in, as
    /// a read it does not serve where it ran.
    Unanswered,
}

/// What a limits read that answered carried: the reported quota windows, the
/// identity the provider reported with it, and when the provider last renewed the home's sign-in,
/// each part empty or absent where the provider said nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderAccountFigures {
    /// All windows on a complete read, including an explicit empty set. Token turns are sparse.
    pub windows: Vec<ProviderQuotaWindow>,
    /// Which windows the provider confirmed it reported completely.
    pub coverage: QuotaCoverage,
    /// Who the provider says the account is.
    pub identity: ObservedAccountIdentity,
    /// When the provider last renewed the home's sign-in, read from its own durable mark.
    pub refreshed_at: Option<WireInstant>,
}

/// The account's identity as the provider reported it, each member absent where it did not; a
/// person's data, so its debug form names only which members are present.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ObservedAccountIdentity {
    /// The account's email.
    pub email: Option<FreeFormText<PROVIDER_ACCOUNT_EMAIL_MAX_LEN>>,
    /// The plan, in the provider's own word.
    pub plan: Option<FreeFormText<PROVIDER_ACCOUNT_PLAN_MAX_LEN>>,
    /// The organization's id.
    pub org_id: Option<FreeFormText<PROVIDER_ACCOUNT_ORG_ID_MAX_LEN>>,
    /// The organization's name.
    pub org_name: Option<FreeFormText<PROVIDER_ACCOUNT_ORG_NAME_MAX_LEN>>,
}

/// A provider's limits read of one account's home, the background observer's one read, run in the
/// home the caller names and no other.
pub trait ProviderObserveLegs: Send + Sync {
    /// Shared ordering with a driver's concurrent quota pushes, where it tracks them.
    fn quota_filing(&self) -> Option<&dyn QuotaFiling> {
        None
    }

    /// Reads `provider_account_id`'s limits in `folders` and no other home, spending no model
    /// turn. Has no bound of its own, the caller bounds it. Fails with the driver's error when the
    /// read could not start or no answer came.
    fn observe(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
    ) -> BoxFuture<'_, Result<ProviderObservation, DriverError>>;

    /// Whether this provider's reads run one at a time across all its accounts, each starting a
    /// process of its own.
    fn reads_one_at_a_time(&self) -> bool;

    /// Whether a turn's end on an account is followed by a read of it, since the provider's turns
    /// bring no full reading of their own.
    fn reads_at_turn_end(&self) -> bool;
}

/// One personal memory store. Only the service that owns the disk can
/// resolve the managed destinations and enumerate the project's names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportStore {
    /// The personal profile in the provider's own path syntax.
    pub profile: PathBuf,
    /// The provider's folder name inside that profile.
    pub folder: String,
    /// Which app-owned folders may receive these notes.
    pub target: MemoryImportTarget,
}

/// The provider chooses the scope. The account registry owns the paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryImportTarget {
    /// Per-conversation notes filed under an attached project in the original place.
    ProjectSummaries {
        /// The personal folder selected before reading the effective settings.
        profile_identity: DirectoryIdentity,
        /// Use this store instead only if the preferred store is absent.
        if_missing: Option<String>,
        /// The subfolder of summary notes inside this store.
        summaries: String,
        /// Ordered metadata keys, ending with the working directory.
        header: Vec<String>,
        /// The optional field between the working directory and the first blank line.
        optional_field: String,
    },
    /// Only the named subfolder of each project under the store.
    Projects {
        /// The extension of the provider's newline-delimited session metadata.
        sessions: String,
        /// The provider's one memory folder name, relative to each project.
        memory: String,
    },
    /// The service's shared agent notes on the host.
    AgentNotes,
}

/// Only the working directory is material to selecting a destination. The rest of
/// a session row is ignored, including conversation text.
#[derive(Deserialize)]
pub struct ProjectSessionHeader {
    /// The directory captured when the provider recorded this session, when present.
    pub cwd: Option<PathBuf>,
}

/// Where the provider keeps the person's memory and which scope receives it.
pub trait ProviderMemoryImportLegs: Send + Sync {
    /// Reads the personal settings for the selected installation. Blocks on
    /// the provider and fails if its selected stores cannot be determined.
    fn memory_import_stores(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> io::Result<Vec<MemoryImportStore>>;
}

/// The provider's model, price selectors and measured counts for one request outside a session.
/// A missing measurement stays absent even when another request reported a zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowTurnSpend {
    /// The model the request ran on, as the provider names it.
    pub model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The provider's exact price lookup model, when supplied.
    pub pricing_model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The provider's own figure for this spend alone, when supplied and valid.
    pub reported_cost: Option<UsdMicros>,
    /// The speed tier it ran at, in the provider's word; `None` at the standard rates.
    pub speed: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The processing region when the provider reports a regional price.
    pub processing_region: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// Cache-write tokens at the longer lifetime, included in the total written.
    pub cache_write_extended_tokens: Option<SafeInt<0>>,
    /// The hosted web searches it ran.
    pub web_search_requests: Option<SafeInt<0>>,
    /// The input tokens, with the cache's read and written tokens taken out.
    pub input_tokens: Option<SafeInt<0>>,
    /// The output tokens.
    pub output_tokens: Option<SafeInt<0>>,
    /// The input tokens read from the provider's cache.
    pub cache_read_tokens: Option<SafeInt<0>>,
    /// The input tokens written to the provider's cache.
    pub cache_write_tokens: Option<SafeInt<0>>,
    /// The reasoning tokens.
    pub reasoning_tokens: Option<SafeInt<0>>,
}

/// What a window-start turn answered: the turn ran and spent, or the provider refused it before
/// any spend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowTurnAnswer {
    /// The turn ran, and this is what each of its requests spent, each at its own model and tier.
    Spent(Vec<WindowTurnSpend>),
    /// The provider refused the turn, which spent nothing.
    Refused,
}

/// Which model a provider can use to start this limit. A scoped choice also
/// covers the account's ordinary limits on the same credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowScope {
    /// Any eligible small model.
    Account,
    /// A specific provider model or alias. The driver's catalog must still offer it.
    Model(String),
}

/// A sessionless turn that starts the closed windows of one account using its own sign-in.
pub trait ProviderWindowTurnLegs: Send + Sync {
    /// Identify the payable scope from the provider's meter. Unknown meters,
    /// including those requiring separate consent, cannot trigger a paid turn.
    fn window_scope(&self, auth: Option<ProviderAuthMode>, limit_id: &str) -> Option<WindowScope>;

    /// Sends one short message to the provider's smallest model on `provider_account_id`'s
    /// account, using `auth_mode` to select its credential in `folders`. Require
    /// [`WindowTurnReceipt::begin_turn`] at the paid handoff. Confirm the answer on
    /// `receipt` before any remaining waits. Return only the sparse quota updates the turn
    /// reported. The caller bounds the turn. Fails on launch, no answer or a failed folder check.
    fn start_window(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        auth_mode: Option<ProviderAuthMode>,
        receipt: WindowTurnReceipt,
    ) -> BoxFuture<'_, Result<Vec<ProviderQuotaWindow>, DriverError>>;
}

/// A provider's read of a pasted token's limits, which the token's own scope cannot read, by one
/// smallest turn in the account's home whose answer carries them.
pub trait ProviderTokenLimitsLegs: Send + Sync {
    /// Reads the limits of `provider_account_id`'s pasted `token` by one such turn, run in
    /// `folders` with the token handed to that one child on the provider's documented channel.
    /// Require [`WindowTurnReceipt::begin_turn`] at the paid handoff. Confirm the answer on
    /// `receipt` independently of the limits reading. The caller bounds the read. Fails on
    /// launch, a missing answer or a failed folder check.
    fn read_token_limits<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
        receipt: WindowTurnReceipt,
    ) -> BoxFuture<'call, Result<ProviderObservation, DriverError>>;
}

/// One running session a switch moves: the session, and the binding its lead runs on, which moves
/// with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionToMove {
    /// The session.
    pub session_id: SessionId,
    /// The binding its lead runs on.
    pub binding_id: RuntimeBindingId,
}

/// How a moved session's first request on the account it moved to went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstRequestAfterMove {
    /// The provider answered it on the new account.
    Ran,
    /// The provider refused it for the new account's login, so the session was handed its
    /// previous account back, bindings included.
    HandedBack,
    /// No request was seen: the session ran no process, or its process ended first.
    Unobserved,
}

/// One session's move onto another account, settled once the move landed.
pub struct SessionAccountMove {
    /// The session.
    pub session_id: SessionId,
    /// How the move ended for the switch that asked it.
    pub outcome: SessionAccountMoveOutcome,
}

/// How one session's move ended for the switch that asked it: landed by it, or replaced by a
/// newer move asked while it waited, whose own answer records the landing.
pub enum SessionAccountMoveOutcome {
    /// The session runs on `provider_account_id`'s account by this move.
    Landed {
        /// The account the session landed on.
        provider_account_id: ProviderAccountId,
        /// The payer the driver replaced at the handoff, if known.
        previous_provider_account_id: Option<ProviderAccountId>,
        /// Settles once the session's first request after the move is answered, refused for its
        /// login or no longer to come; fails with the driver's error where a hand-back could not
        /// be made, the session then left on the account it moved to.
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    },
    /// A newer move took this one's place while it waited, and the session landed on
    /// `landed_on`'s account by that move, which reports the landing itself.
    Replaced {
        /// The account the session landed on.
        landed_on: ProviderAccountId,
    },
}

/// Sent once each move has landed or waits for the driver's next safe handoff. A newer switch
/// can replace a waiting move. A dropped sender also ends the wait for acceptance.
pub type SwitchMovesAccepted = oneshot::Sender<()>;

/// Moves sessions and their bindings when the provider can change accounts safely.
pub trait ProviderSwitchLegs: Send + Sync {
    /// Move each session onto `to` for `actor`, telling `accepted` once every move has landed
    /// or is waiting in the driver. Report the previous payer at handoff, distinguish replaced
    /// moves and return failures per session. Report any unnamed sessions separately for `actor`.
    fn move_sessions(
        &self,
        to: ProviderAccountId,
        sessions: Vec<SessionToMove>,
        actor: DeviceId,
        accepted: SwitchMovesAccepted,
    ) -> BoxFuture<'_, Vec<Result<SessionAccountMove, (SessionId, DriverError)>>>;
}

impl ProviderSignInObservation {
    /// The status read taken now: signed in with `signed_in_mode`, the account named only where
    /// `is_account_named` and it is signed in, or signed out where `signed_in_mode` is `None`.
    pub fn read_now(signed_in_mode: Option<ProviderAuthMode>, is_account_named: bool) -> Self {
        let (state, observed_auth_mode) = match signed_in_mode {
            Some(mode) => (ProviderAccountHealthState::Authenticated, mode),
            None => (
                ProviderAccountHealthState::ReauthRequired,
                ProviderAuthMode::None,
            ),
        };
        Self {
            health: HealthObservation {
                state,
                observed_at: WireInstant::now(),
            },
            is_account_named: is_account_named && signed_in_mode.is_some(),
            observed_auth_mode: Some(observed_auth_mode),
            identity: ObservedAccountIdentity::default(),
            sign_in_needed_at_estimate: None,
        }
    }
}

/// `text` as a sign-in address when it parses as an `https:` address on one of `hosts` with no
/// port of its own or embedded credentials. Other addresses are refused.
pub fn read_sign_in_address(
    text: &str,
    hosts: &[&str],
) -> Option<HttpsAddress<PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN>> {
    let address = HttpsAddress::new(text)?;
    let parsed = url::Url::parse(address.as_str()).ok()?;
    let is_provider_host = parsed.host_str().is_some_and(|host| hosts.contains(&host));
    (is_provider_host
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(address)
}

impl std::fmt::Debug for ObservedAccountIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObservedAccountIdentity")
            .field("has_email", &self.email.is_some())
            .field("has_plan", &self.plan.is_some())
            .field("has_org_id", &self.org_id.is_some())
            .field("has_org_name", &self.org_name.is_some())
            .finish()
    }
}

impl SessionAccountMove {
    /// `session_id`'s move onto `provider_account_id`'s account whose first request settles as
    /// `first_request` does.
    pub fn landed(
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        previous_provider_account_id: Option<ProviderAccountId>,
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    ) -> Self {
        Self {
            session_id,
            outcome: SessionAccountMoveOutcome::Landed {
                provider_account_id,
                previous_provider_account_id,
                first_request,
            },
        }
    }

    /// `session_id`'s move onto `provider_account_id`'s account whose first request the driver
    /// does not watch, which settles at once as [`FirstRequestAfterMove::Unobserved`].
    pub fn unobserved(
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        previous_provider_account_id: Option<ProviderAccountId>,
    ) -> Self {
        Self::landed(
            session_id,
            provider_account_id,
            previous_provider_account_id,
            futures::future::ready(Ok(FirstRequestAfterMove::Unobserved)).boxed(),
        )
    }

    /// `session_id`'s move onto `provider_account_id`'s account whose first request settles as
    /// `first_request` answers, a dropped sender settling it as
    /// [`FirstRequestAfterMove::Unobserved`].
    pub fn watched(
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        previous_provider_account_id: Option<ProviderAccountId>,
        first_request: oneshot::Receiver<Result<FirstRequestAfterMove, DriverError>>,
    ) -> Self {
        Self::landed(
            session_id,
            provider_account_id,
            previous_provider_account_id,
            first_request
                .map(|answer| answer.unwrap_or(Ok(FirstRequestAfterMove::Unobserved)))
                .boxed(),
        )
    }

    /// `session_id`'s move a newer one replaced, the session landing on `landed_on`'s account.
    pub fn replaced(session_id: SessionId, landed_on: ProviderAccountId) -> Self {
        Self {
            session_id,
            outcome: SessionAccountMoveOutcome::Replaced { landed_on },
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl SessionAccountMove {
    /// The landed move's first request, for a test of a move it knows landed; panics on a move a
    /// newer one replaced.
    pub fn into_first_request(
        self,
    ) -> BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>> {
        match self.outcome {
            SessionAccountMoveOutcome::Landed { first_request, .. } => Some(first_request),
            SessionAccountMoveOutcome::Replaced { .. } => None,
        }
        .expect("the test's move landed, no newer one replacing it")
    }
}
