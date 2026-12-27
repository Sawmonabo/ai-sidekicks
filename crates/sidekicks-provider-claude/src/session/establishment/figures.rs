//! The figures a session's creation reads beside its spawn, from one process that keeps nothing in
//! the session's folder on its model: the command choices its session holds and the reply reserve
//! of its model, each read once per key of the installed build and shared, and the reply reserve
//! read again for a model the session moved to. A failed read is recorded and held as its reason,
//! and the next session reads it again. A few such processes run at once, so a burst of session
//! starts, a daemon start resuming many sleeping sessions among them, reads its figures in turn.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Semaphore;

use crate::session::answered_commands::{
    ClaudeCommandChoices, read_claude_command_choices, unreadable_claude_command_choices,
};
use crate::session::context_reading::ClaudeDraftContext;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::model_figures::{ClaudeFigureResult, ClaudeModelFigures};
use crate::session::permission_level::ClaudeOfferedLevels;
use crate::session::reply_reserve::{ClaudeReplyReserve, derive_claude_reply_reserve};
use crate::session::state::ClaudeHeldCommandChoices;
use crate::session::transport::readings::{ClaudeCatalogRead, ClaudeSessionFolderReadRequest};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;

/// How many figure-reading processes run at once. Each is a Claude Code process of about the
/// memory a session's own takes, so two keep a burst of starts to two at a time, and a read that
/// waited skips the context windows the reads before it found.
const FIGURE_READ_TURNS: usize = 2;

// What one creation-time process reads for a session, shared by its two figures.
type CreationRead = Shared<BoxFuture<'static, ClaudeFigureResult<CreationFigures>>>;

// The two figures a creation-time process gives.
#[derive(Clone)]
struct CreationFigures {
    command_choices: ClaudeCommandChoices,
    reply_reserve: ClaudeReplyReserve,
}

/// The figures held for the installed Claude Code build, replaced by an empty store once the
/// daemon reads another build.
pub(crate) struct ClaudeHeldFigures {
    starts: Arc<dyn ClaudeProcessStarts>,
    rules: PathRules,
    current: Mutex<HashMap<Option<WslPlace>, Arc<ClaudeModelFigures>>>,
    // Held by each figure-reading process from its start to its end.
    read_turns: Arc<Semaphore>,
}

impl ClaudeHeldFigures {
    /// An empty store, read through `starts` in a place that spells paths by `rules`.
    pub(crate) fn new(starts: Arc<dyn ClaudeProcessStarts>, rules: PathRules) -> Self {
        Self {
            starts,
            rules,
            current: Mutex::default(),
            read_turns: Arc::new(Semaphore::new(FIGURE_READ_TURNS)),
        }
    }

    /// Each installation holds its own catalog. A new version replaces the readings from
    /// that installation alone, even when another distribution runs the same version.
    pub(crate) fn for_build(
        &self,
        guest: Option<&GuestHome>,
        report: Option<&DriverCliVersionReport>,
    ) -> Arc<ClaudeModelFigures> {
        let rules = guest.map_or(self.rules, |_| PathRules::Posix);
        let mut stores = lock(&self.current);
        let place = guest.map(|guest| guest.place.clone());
        let version = report.and_then(|report| report.parsed_version.as_deref());
        if report.is_some() && version.is_none() {
            // Do not carry a previous catalog forward or share one under an unknown version.
            stores.remove(&place);
            return Arc::new(ClaudeModelFigures::new(None, rules));
        }
        let current = stores
            .entry(place)
            .or_insert_with(|| Arc::new(ClaudeModelFigures::new(None, rules)));
        if let Some(version) = version
            && current.build_version.get_or_init(|| version.to_owned()) != version
        {
            *current = Arc::new(ClaudeModelFigures::new(Some(version.to_owned()), rules));
        }
        Arc::clone(current)
    }

    /// The account's latest level reading, shared with catalog reads. A failed read is recorded
    /// and retried on the next request, without confirming Auto or ruling out the sandbox.
    pub(crate) async fn read_offered_levels(
        &self,
        environment: &[(String, String)],
        guest: Option<Arc<GuestHome>>,
        account: ProviderAccountId,
    ) -> ClaudeOfferedLevels {
        let is_guest = guest.is_some();
        let starts = Arc::clone(&self.starts);
        let turns = Arc::clone(&self.read_turns);
        let result = self
            .for_build(guest.as_deref(), None)
            .offered_levels(account.clone(), || {
                let environment = environment.to_vec();
                async move {
                    let _turn = take_read_turn(&turns).await;
                    let catalog = starts
                        .read_model_catalog(
                            guest,
                            environment,
                            account,
                            ClaudeCatalogRead::Initialize,
                        )
                        .await
                        .map_err(Arc::new)?;
                    Ok(ClaudeOfferedLevels::from_catalog(&catalog))
                }
            })
            .await;
        match result {
            Ok(offered) => offered,
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ControlOnlyReadFailed,
                    None,
                    "the model catalog read for a session's levels",
                    &*error,
                );
                ClaudeOfferedLevels::unread(is_guest)
            }
        }
    }

    /// Start both shared reads once the session's model is known. A failed read is
    /// recorded and held as the reason the choices are unavailable.
    pub(crate) fn read_creation_figures(
        self: &Arc<Self>,
        legs: &ClaudeSpawnBoundLegs,
        opening: Option<(&DriverCliVersionReport, &ClaudeDraftContext)>,
    ) -> ClaudeHeldCommandChoices {
        let figures = self.for_build(legs.guest.as_deref(), None);
        let place = folder_read_of(legs, &legs.model, &legs.payer.id);
        if let Some((version, context)) = opening
            && let Some(build) = version.parsed_version.as_ref()
            && figures.build_version.get() == Some(build)
            && context.model.as_deref() == Some(place.model.as_str())
            && let Some(window) = context.window
        {
            figures.record_opening_window(&place.spawn_environment, &place.model, window.get());
        }
        let session_id = legs.session_id;
        let creation = self.creation_read(&figures, &place);
        let choices_read = {
            let creation = creation.clone();
            move || async move { creation.await.map(|figures| figures.command_choices) }
        };
        let reserve_read =
            move || async move { creation.await.map(|figures| figures.reply_reserve) };
        let choices = figures.command_choices(&place, choices_read);
        let reserve = figures.reply_reserve(&place, reserve_read);
        let held_choices = async move {
            match choices.await {
                Ok(choices) => choices,
                Err(error) => {
                    record_read_failure(session_id, "the creation-time figures read", &error);
                    unreadable_claude_command_choices(&error.to_string())
                }
            }
        }
        .boxed()
        .shared();
        // Keep the reads alive without waiting for the control process.
        drop(tokio::spawn(held_choices.clone()));
        drop(tokio::spawn(reserve));
        held_choices
    }

    /// The command choices `place` offers, as Settings reads them: the held read's, else one
    /// process that keeps nothing, started in turn with the other figure reads and shared with
    /// every session and Settings read waiting on the same folder and config folder. Fails with
    /// the read's failure, which is not held.
    pub(crate) async fn read_command_choices(
        self: &Arc<Self>,
        place: &ClaudeSessionFolderReadRequest,
    ) -> ClaudeFigureResult<ClaudeCommandChoices> {
        let figures = self.for_build(place.guest.as_deref(), None);
        let held = Arc::clone(self);
        let request = place.clone();
        let guest = request.guest.clone();
        figures
            .command_choices(place, move || async move {
                let _turn = take_read_turn(&held.read_turns).await;
                let reading = held
                    .starts
                    .read_settings_choices(request)
                    .await
                    .map_err(Arc::new)?;
                held.for_build(guest.as_deref(), Some(&reading.build_version));
                Ok(read_claude_command_choices(&reading))
            })
            .await
    }

    /// The reply reserve of `running_model`, the model `legs`' session runs on now: the one held
    /// for it at the session's endpoint, else one read in its own process that keeps nothing on
    /// `provider_account_id`'s account. Fails with the read's failure.
    pub(crate) async fn read_reply_reserve_for(
        &self,
        legs: &ClaudeSpawnBoundLegs,
        running_model: &str,
        provider_account_id: &ProviderAccountId,
    ) -> ClaudeFigureResult<ClaudeReplyReserve> {
        let figures = self.for_build(legs.guest.as_deref(), None);
        let place = folder_read_of(legs, running_model, provider_account_id);
        let read = {
            let (starts, place, model) = (
                Arc::clone(&self.starts),
                place.clone(),
                running_model.to_owned(),
            );
            let read_turns = Arc::clone(&self.read_turns);
            move || async move {
                let _turn = take_read_turn(&read_turns).await;
                starts
                    .read_reply_reserve(place)
                    .await
                    .map(|reads| derive_claude_reply_reserve(&model, &reads))
                    .map_err(Arc::new)
            }
        };
        figures.reply_reserve(&place, read).await
    }

    // The one process that reads both creation figures, started by whichever figure is read
    // first once a read turn is free, which notes the build it ran and records the context
    // windows it read in that build's store.
    fn creation_read(
        self: &Arc<Self>,
        figures: &Arc<ClaudeModelFigures>,
        place: &ClaudeSessionFolderReadRequest,
    ) -> CreationRead {
        let held = Arc::clone(self);
        let figures = Arc::clone(figures);
        let place = place.clone();
        async move {
            // Taken before the read models are listed, so a read that waited skips what the reads
            // before it found.
            let _turn = take_read_turn(&held.read_turns).await;
            let read_models = figures.context_read_models(&place.spawn_environment);
            let environment = place.spawn_environment.clone();
            let model = place.model.clone();
            let guest = place.guest.clone();
            let mut reading = held
                .starts
                .read_creation_figures(place, read_models)
                .await
                .map_err(Arc::new)?;
            let store = held.for_build(guest.as_deref(), Some(&reading.commands.build_version));
            store.record_context_reads(&environment, std::mem::take(&mut reading.context_reads));
            Ok(CreationFigures {
                command_choices: read_claude_command_choices(&reading.commands),
                reply_reserve: derive_claude_reply_reserve(&model, &reading.reply_reserve_reads),
            })
        }
        .boxed()
        .shared()
    }
}

// A turn to run one figure-reading process, held until its process has ended.
async fn take_read_turn(read_turns: &Semaphore) -> tokio::sync::SemaphorePermit<'_> {
    read_turns
        .acquire()
        .await
        .expect("the figure reads' turns are never closed")
}

// Where a control-only process reads a figure of `legs`' session on `model`.
fn folder_read_of(
    legs: &ClaudeSpawnBoundLegs,
    model: &str,
    provider_account_id: &ProviderAccountId,
) -> ClaudeSessionFolderReadRequest {
    ClaudeSessionFolderReadRequest {
        guest: legs.guest.clone(),
        spawn_environment: legs.spawn_environment.clone(),
        working_directory: legs.working_directory.clone(),
        model: model.to_owned(),
        provider_account_id: provider_account_id.clone(),
    }
}

fn record_read_failure(
    session_id: SessionId,
    step: &str,
    error: &Arc<impl std::error::Error + 'static>,
) {
    record_unheard_claude_failure(
        DriverDiagnosticKind::ControlOnlyReadFailed,
        session_id,
        step,
        &**error,
    );
}
