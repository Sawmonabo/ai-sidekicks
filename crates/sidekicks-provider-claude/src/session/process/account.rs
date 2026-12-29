//! The account one Claude Code process runs on, shared by its output reader, its control-frame
//! reader and its session's stream, so a move onto another account moves it for all three, with
//! when each move was made, so a request its export states later is charged to the account it ran
//! on.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::WindowTurnReceipt;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::unix_time::read_unix_time_ms;

use crate::account::ClaudeProbeFolders;

/// Retain the selected payer or probe folders even when no token is supplied.
#[derive(Default)]
pub(crate) struct ClaudeLaunchToken {
    /// A pasted token takes precedence over a token read from the account.
    pub(crate) value: Option<SecretString>,
    /// The folders to verify at launch.
    pub(super) selection: Option<ClaudeProbeFolders>,
    /// Permission to send a paid prompt on the command line.
    pub(super) window: Option<WindowTurnReceipt>,
}

impl ClaudeLaunchToken {
    /// Bind the process to its original payer, independently of the configuration home.
    pub(crate) fn for_account(folders: ProviderAccountFolders) -> Self {
        Self::for_probe(ClaudeProbeFolders::for_account(folders), None)
    }

    /// Bind any supplied or subsequently resolved token to the probe's selected folders.
    pub(crate) fn for_probe(selection: ClaudeProbeFolders, value: Option<SecretString>) -> Self {
        Self {
            selection: Some(selection),
            value,
            window: None,
        }
    }

    /// Carry the observer's admission through preparation and the spawner queue.
    pub(crate) fn with_window(mut self, receipt: WindowTurnReceipt) -> Self {
        self.window = Some(receipt);
        self
    }
}

// How many of a process's account moves are kept for the requests its export states after them;
// past it no earlier timestamp can identify the payer.
const MOVES_KEPT: usize = 16;

/// The account a process runs on, made at its launch; each clone shares it. Empty for a short read
/// that names no account.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeProcessAccount(Arc<Mutex<ClaudeProcessSignIn>>);

// The account the process launched on, the one it runs on now, and its latest moves, each by the
// Unix millisecond it was made at, after the account it ran on before every kept one.
#[derive(Debug, Default)]
struct ClaudeProcessSignIn {
    launch_account: Option<ProviderAccountId>,
    // A queued event loses authority permanently on a move, even a move back.
    admission: Arc<()>,
    moved: tokio::sync::watch::Sender<()>,
    provider_account_id: Option<ProviderAccountId>,
    // Only the latest lead can be recapped. An overage on it rules out a background pass.
    blocked_recap: Option<RunId>,
    // A delayed request outside the retained history must not inherit its successor.
    truncated: bool,
    moves: VecDeque<(u64, ProviderAccountId)>,
}

impl ClaudeProcessAccount {
    /// The account of a process launched on `provider_account_id`'s home, `None` naming none.
    pub(crate) fn new(provider_account_id: Option<ProviderAccountId>) -> Self {
        Self(Arc::new(Mutex::new(ClaudeProcessSignIn {
            launch_account: provider_account_id.clone(),
            admission: Arc::new(()),
            moved: tokio::sync::watch::Sender::default(),
            provider_account_id,
            blocked_recap: None,
            truncated: false,
            moves: VecDeque::new(),
        })))
    }

    /// Whether the process launched on `provider_account_id`'s account, so what it read at its
    /// start, its model catalog among them, is that account's.
    pub(crate) fn is_launched_on(&self, provider_account_id: &ProviderAccountId) -> bool {
        lock(&self.0).launch_account.as_ref() == Some(provider_account_id)
    }

    /// The account the process runs on now.
    pub(crate) fn read(&self) -> Option<ProviderAccountId> {
        lock(&self.0).provider_account_id.clone()
    }

    /// Remember an explicit restriction even after the request's allowance has been consumed.
    pub(crate) fn block_recap(&self, account: &ProviderAccountId, run_id: RunId) {
        let mut sign_in = lock(&self.0);
        if sign_in.provider_account_id.as_ref() == Some(account) {
            sign_in.blocked_recap = Some(run_id);
        }
    }

    /// A missing quota event is normal, particularly on non-subscription accounts.
    pub(crate) fn recap_blocked(&self, run_id: RunId) -> bool {
        lock(&self.0).blocked_recap == Some(run_id)
    }

    /// Capture the account and this uninterrupted period of work on it together.
    pub(crate) fn admission(&self) -> Option<(ProviderAccountId, Weak<()>)> {
        let account = lock(&self.0);
        Some((
            account.provider_account_id.clone()?,
            Arc::downgrade(&account.admission),
        ))
    }

    /// Wake pending decisions on the same move that replaces the admission.
    pub(crate) fn watch_admission(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        let sign_in = lock(&self.0);
        sign_in.provider_account_id.as_ref()?;
        Some(sign_in.moved.subscribe())
    }

    /// The account the process ran on at `at_ms`, in Unix milliseconds.
    pub(crate) fn read_at(&self, at_ms: u64) -> Option<ProviderAccountId> {
        let sign_in = lock(&self.0);
        if sign_in.moves.is_empty() {
            return sign_in.launch_account.clone();
        }
        if at_ms == 0 || sign_in.moves.iter().any(|(time, _)| *time == at_ms) {
            return None;
        }
        match sign_in.moves.iter().rev().find(|(time, _)| *time < at_ms) {
            Some((_, account)) => Some(account.clone()),
            None if sign_in.truncated => None,
            None => sign_in.launch_account.clone(),
        }
    }

    /// Moves the process onto `provider_account_id`'s account now, for every holder at once.
    pub(crate) fn move_to(&self, provider_account_id: ProviderAccountId) {
        let mut sign_in = lock(&self.0);
        let now = read_unix_time_ms();
        if let Some(through) = sign_in
            .moves
            .back()
            .map(|(time, _)| *time)
            .filter(|time| *time > now)
        {
            // After a clock rollback timestamps cannot identify a payer until
            // the previous high watermark is crossed.
            sign_in.moves.clear();
            sign_in
                .moves
                .push_back((through, provider_account_id.clone()));
            sign_in.truncated = true;
        } else {
            if sign_in.moves.len() >= MOVES_KEPT {
                sign_in.moves.pop_front();
                sign_in.truncated = true;
            }
            sign_in.moves.push_back((now, provider_account_id.clone()));
        }
        sign_in.admission = Arc::new(());
        sign_in.blocked_recap = None;
        sign_in.moved.send_replace(());
        sign_in.provider_account_id = Some(provider_account_id);
    }
}
