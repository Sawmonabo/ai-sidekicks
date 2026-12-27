//! Claude Code's figures that no session request returns: a model's context window and reply
//! reserve, and the style and advisor choices a session's folder and account offer. Each is read
//! in a short control-only process, so it is held for the daemon's life and read once per key of
//! one installed build; a new build starts an empty store, since a build can change every figure.
//! - A window and a reply reserve are keyed by the model and the API endpoint the process was
//!   given, the provider it was switched to and that provider's base address, since another
//!   provider or a proxy changes both.
//! - Style and advisor choices are keyed by the session's folder, whose own styles are listed, and
//!   its config folder, whose sign-in decides the advisors.
//!
//! A read in flight is shared: sessions created together wait on one process, which runs to its
//! end even when every waiter is gone, and a failed read is dropped so the next session reads
//! again, whether a waiter saw it fail or none was left to. The store holds one entry per folder
//! and config home and one per endpoint and model: tens of entries of a few hundred bytes over the
//! daemon's life, never evicted.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::diagnostics::OnceReportedDiagnostics;
use sidekicks_provider::record_readers::{read_count, read_non_empty_string};
use sidekicks_std::mutex_lock::lock;

use crate::session::answered_commands::ClaudeCommandChoices;
use crate::session::context_reading::{claude_window_model_id, matches_marked_request};
use crate::session::permission_level::ClaudeOfferedLevels;
use crate::session::reply_reserve::{ClaudeReplyReserve, read_context_reply};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::readings::{ClaudeModelContextRead, ClaudeSessionFolderReadRequest};
use crate::spawn::environment::{
    CLAUDE_GATEWAY_SWITCH_VARIABLE, CLAUDE_PROVIDER_SWITCH_VARIABLES, claude_config_folder,
};
use crate::spawn::launch::ClaudeLaunchError;

/// Each provider's base address, which points Claude Code at an API endpoint other than its
/// default.
const CLAUDE_BASE_ADDRESS_VARIABLES: [&str; 7] = [
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
];

/// A figure read every waiter shares: its process's result, a failure shared whole.
pub(crate) type ClaudeFigureResult<T> = Result<T, Arc<ClaudeLaunchError>>;

// A read in flight or done, cloned by each waiter.
type SharedRead<T> = Shared<BoxFuture<'static, ClaudeFigureResult<T>>>;

// The reads held under one kind of key.
type HeldReads<K, T> = Arc<Mutex<HashMap<K, SharedRead<T>>>>;

/// The endpoint a process sends its requests to: the value its environment gives each switch that
/// moves Claude Code off Anthropic's own API, the gateway's included, then each base address; all
/// `None` is Claude Code's default.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClaudeEndpoint(Vec<Option<String>>);

/// A model at an endpoint, which a window and a reply reserve are read for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClaudeModelKey {
    endpoint: ClaudeEndpoint,
    model: String,
}

/// A session's folder and the config folder its process reads, which its choices are read for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClaudeChoicesKey {
    working_directory: PathBuf,
    config_folder: Option<PathBuf>,
}

/// The context reads made against one endpoint.
#[derive(Default)]
struct EndpointContextReads {
    context_windows: HashMap<String, u64>,
    // Each model a read was asked for or answered for, a refused one included.
    read_models: HashSet<String>,
}

/// The figures held for one installed Claude Code build.
pub(crate) struct ClaudeModelFigures {
    /// The build version these figures describe; unset until the daemon notes one, which a figure
    /// read notes for its own process before it records a figure.
    pub(crate) build_version: OnceLock<String>,
    /// Unreadable model rows are reported once per build, across catalog refreshes.
    pub(crate) catalog_reports: Mutex<OnceReportedDiagnostics>,
    rules: PathRules,
    levels: HeldReads<ProviderAccountId, ClaudeOfferedLevels>,
    command_choices: HeldReads<ClaudeChoicesKey, ClaudeCommandChoices>,
    reply_reserves: HeldReads<ClaudeModelKey, ClaudeReplyReserve>,
    context_reads: Mutex<HashMap<ClaudeEndpoint, EndpointContextReads>>,
}

impl ClaudeModelFigures {
    /// An empty store for the build `build_version`, whose processes run in a place that spells
    /// paths and environment names by `rules`.
    pub(crate) fn new(build_version: Option<String>, rules: PathRules) -> Self {
        Self {
            build_version: build_version.map_or_default(OnceLock::from),
            rules,
            catalog_reports: Mutex::default(),
            levels: Arc::default(),
            command_choices: Arc::default(),
            reply_reserves: Arc::default(),
            context_reads: Mutex::default(),
        }
    }

    /// The account's level reading, sharing a first read and forgetting any failed attempt.
    pub(crate) async fn offered_levels<Read>(
        &self,
        account: ProviderAccountId,
        read: impl FnOnce() -> Read,
    ) -> ClaudeFigureResult<ClaudeOfferedLevels>
    where
        Read: Future<Output = ClaudeFigureResult<ClaudeOfferedLevels>> + Send + 'static,
    {
        read_once(&self.levels, account, read, Result::is_ok).await
    }

    /// A live menu uses the last completed account reading without launching a process.
    pub(crate) fn held_levels(&self, account: &ProviderAccountId) -> Option<ClaudeOfferedLevels> {
        let held = lock(&self.levels).get(account)?.clone();
        tokio::task::unconstrained(held).now_or_never()?.ok()
    }

    /// Replaces any older answer when a draft or a catalog refresh reads the account.
    pub(crate) fn record_levels(&self, account: ProviderAccountId, levels: ClaudeOfferedLevels) {
        lock(&self.levels).insert(account, futures::future::ready(Ok(levels)).boxed().shared());
    }

    /// The style and advisor choices of `place`'s folder and config folder: the held read's
    /// result, else `read`'s, which runs once however many sessions wait on it. Fails with the
    /// read's failure, shared with every waiter, and then forgets it.
    pub(crate) fn command_choices<Read, Start>(
        &self,
        place: &ClaudeSessionFolderReadRequest,
        read: Start,
    ) -> impl Future<Output = ClaudeFigureResult<ClaudeCommandChoices>> + use<Read, Start>
    where
        Start: FnOnce() -> Read,
        Read: Future<Output = ClaudeFigureResult<ClaudeCommandChoices>> + Send + 'static,
    {
        let key = ClaudeChoicesKey {
            working_directory: place.working_directory.clone(),
            config_folder: claude_config_folder(&place.spawn_environment, self.rules),
        };
        read_once(&self.command_choices, key, read, Result::is_ok)
    }

    /// Register a reply reserve before returning so a concurrent compaction request
    /// joins the same read, including its failure.
    pub(crate) fn reply_reserve<Read, Start>(
        &self,
        place: &ClaudeSessionFolderReadRequest,
        read: Start,
    ) -> impl Future<Output = ClaudeFigureResult<ClaudeReplyReserve>> + use<Read, Start>
    where
        Start: FnOnce() -> Read,
        Read: Future<Output = ClaudeFigureResult<ClaudeReplyReserve>> + Send + 'static,
    {
        let key = ClaudeModelKey {
            endpoint: ClaudeEndpoint::of(&place.spawn_environment, self.rules),
            model: place.model.clone(),
        };
        // A successful process can still refuse the measurement or send an unreadable reply.
        read_once(&self.reply_reserves, key, read, |result| {
            matches!(result, Ok(ClaudeReplyReserve::Read { .. }))
        })
    }

    /// Record the uncapped window of the model resolved for a draft or a new session.
    pub(crate) fn record_opening_window(
        &self,
        spawn_environment: &[(String, String)],
        model: &str,
        window: u64,
    ) {
        let endpoint = ClaudeEndpoint::of(spawn_environment, self.rules);
        lock(&self.context_reads)
            .entry(endpoint)
            .or_default()
            .record_window(model, window);
    }

    /// The context window read for a catalog row's model id at the endpoint `spawn_environment`
    /// sets, in tokens; `None` until a read lands.
    pub(crate) fn context_window_of(
        &self,
        spawn_environment: &[(String, String)],
        model: &str,
    ) -> Option<u64> {
        lock(&self.context_reads)
            .get(&ClaudeEndpoint::of(spawn_environment, self.rules))?
            .context_windows
            .get(model)
            .copied()
    }

    /// Every model whose context read at that endpoint is done, for the next read to skip.
    pub(crate) fn context_read_models(
        &self,
        spawn_environment: &[(String, String)],
    ) -> HashSet<String> {
        lock(&self.context_reads)
            .get(&ClaudeEndpoint::of(spawn_environment, self.rules))
            .map_or_default(|reads| reads.read_models.clone())
    }

    /// Records the context reads one process started in `spawn_environment` made; a refused or
    /// unreadable one keeps no window.
    pub(crate) fn record_context_reads(
        &self,
        spawn_environment: &[(String, String)],
        reads: Vec<ClaudeModelContextRead>,
    ) {
        let endpoint = ClaudeEndpoint::of(spawn_environment, self.rules);
        let mut context_reads = lock(&self.context_reads);
        let endpoint_reads = context_reads.entry(endpoint).or_default();
        for read in reads {
            if let Some((model, window)) = read.measured {
                endpoint_reads.record_window(&model, window.get());
            }
            if let Some(model) = read.requested_model {
                endpoint_reads.read_models.insert(model);
            }
        }
    }
}

impl ClaudeModelContextRead {
    /// Resolve the measurement once, before the next catalog model is chosen.
    /// A refused or incomplete read records only the requested full id.
    pub(crate) fn from_reply(
        declaration: &ClaudeInitializeDeclaration,
        requested_model: Option<String>,
        reply: Option<&RawValue>,
    ) -> Self {
        let usage = read_context_reply(reply);
        let measured = read_non_empty_string(&usage, "model")
            .zip(read_count(&usage, "rawMaxTokens").and_then(SafeInt::new))
            .map(|(reported, window)| {
                let running = claude_window_model_id(declaration, reported);
                let model = requested_model
                    .as_ref()
                    .filter(|id| matches_marked_request(id, &running))
                    .cloned()
                    .unwrap_or(running);
                (model, window)
            });
        Self {
            requested_model,
            measured,
        }
    }
}

impl EndpointContextReads {
    fn record_window(&mut self, model: &str, window: u64) {
        self.read_models.insert(model.to_owned());
        self.context_windows.insert(model.to_owned(), window);
    }
}

impl ClaudeEndpoint {
    fn of(spawn_environment: &[(String, String)], rules: PathRules) -> Self {
        Self(
            CLAUDE_PROVIDER_SWITCH_VARIABLES
                .iter()
                .chain([&CLAUDE_GATEWAY_SWITCH_VARIABLE])
                .chain(&CLAUDE_BASE_ADDRESS_VARIABLES)
                .map(|name| {
                    rules
                        .environment_value(spawn_environment, name)
                        .map(str::to_owned)
                })
                .collect(),
        )
    }
}

// The held read of `key`, else `read` started in its own task, so it runs to its end with no
// waiter left. A held read that already failed counts as none, so a new read replaces it even when
// no waiter saw the failure; a failed read is also forgotten by the waiter that sees it, and only
// while it is still the one held, so a later read in its place stays.
fn read_once<K, T, Read, Start>(
    held: &HeldReads<K, T>,
    key: K,
    read: Start,
    is_reusable: fn(&ClaudeFigureResult<T>) -> bool,
) -> impl Future<Output = ClaudeFigureResult<T>> + use<K, T, Read, Start>
where
    K: Clone + Eq + Hash,
    T: Clone + Send + Sync + 'static,
    Start: FnOnce() -> Read,
    Read: Future<Output = ClaudeFigureResult<T>> + Send + 'static,
{
    let shared = {
        let mut reads = lock(held);
        let live_read = reads.get(&key).filter(|held_read| {
            // Polled once without waiting: a finished read answers at once, and `unconstrained`
            // keeps tokio's task budget from making it look unfinished.
            tokio::task::unconstrained((*held_read).clone())
                .now_or_never()
                .as_ref()
                .is_none_or(is_reusable)
        });
        if let Some(shared) = live_read {
            shared.clone()
        } else {
            let task = tokio::spawn(read());
            let shared = async move {
                task.await
                    .expect("a figure read is never aborted, and a panic ends the daemon")
            }
            .boxed()
            .shared();
            reads.insert(key.clone(), shared.clone());
            shared
        }
    };
    let held = Arc::clone(held);
    async move {
        let result = shared.clone().await;
        if !is_reusable(&result) {
            let mut reads = lock(&held);
            if reads
                .get(&key)
                .is_some_and(|held_read| held_read.ptr_eq(&shared))
            {
                reads.remove(&key);
            }
        }
        result
    }
}
