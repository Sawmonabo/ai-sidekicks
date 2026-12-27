//! A Codex session's context reading: the usable window, the last request's totals against it and
//! the compaction stops. A usage report of the session's own conversation gives the window and
//! the totals; as the session opens, and again whenever its model, window or calibrated limit
//! changes, a settings reading with no usage is published, its window from Codex's catalog, which
//! the daemon's intake gives the usage it holds or kept on the same window. The top stop is where
//! Codex compacts, the limit the calibration measured, else Codex's own default point; the bottom
//! stop is the session's fixed start, its conversation's first request's input, plus a tenth of
//! the window. The fixed start is kept on the session's binding, so a resume reads it back.

use std::error::Error;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionCompactionBound, SessionContextBreakdown, SessionContextReading, SessionContextUsage,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::number::Percent;
use sidekicks_provider::driver::context_window::share_percent;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::usage_delta_accountant::WindowTelemetry;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::compaction::bound::CodexCompactionSettings;
use crate::lifecycle::CodexDriverParts;
use crate::model_windows::CodexModelWindow;
use crate::notification_routing::CodexContextWindowReading;
use crate::service::command::catalog::CatalogSelection;
use crate::service::home::CodexConversationHome;
use crate::session::state::CodexSessionRecord;

/// The key of a binding's recovery data that keeps its conversation's fixed start, in tokens.
const FIXED_START_TOKENS_KEY: &str = "contextFixedStartTokens";

/// The model, chosen window and calibrated compaction limit a reading is composed for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexReadingSettings {
    model: String,
    requested_window: Option<u64>,
    window: Option<CodexModelWindow>,
    compaction: CodexCompactionSettings,
    /// The limit the calibration measured for the session's build, model and window, in tokens,
    /// `None` while it is unknown.
    calibrated_limit_tokens: Option<u64>,
}

/// What a conversation's binding keeps of its context reading, which a resume reads back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexKeptContext {
    /// The conversation's fixed start, in tokens, `None` while it is unknown.
    pub(crate) fixed_start_tokens: Option<u64>,
}

/// A binding and the context kept on it or being written to it.
type KeptMark = (RuntimeBindingId, CodexKeptContext);

/// Where an opening session's context reading starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexContextStart {
    /// A new conversation: its first request's input sets the fixed start.
    FirstRequest,
    /// A resumed conversation, with what its binding kept; a fixed start it did not keep stays
    /// unknown, since the first report after a resume is not the conversation's start.
    Kept(CodexKeptContext),
}

/// One session's context readings, published on its task: from each usage report, and with no
/// usage as it opens and on each change of its model, window or calibrated limit.
pub(crate) struct CodexSessionContextReadings {
    session_id: SessionId,
    // Whether the first request's report may set the fixed start: only on a new conversation.
    notes_first_request: bool,
    // On a resumed conversation, what its binding kept, until the first binding is noted.
    resumed_with: Option<CodexKeptContext>,
    // The binding and the context last kept on it or being written to it, so each change is
    // written once.
    kept_on: Arc<Mutex<Option<KeptMark>>>,
    // Held across each write of the binding's recovery data, so an older write never lands after
    // a newer one.
    binding_writes: Arc<tokio::sync::Mutex<()>>,
    // The settings the last reading was composed for, or is being composed for off the session's
    // task; `None` before the first, so the opening publishes one.
    published_for: Option<CodexReadingSettings>,
    // What was published, so a reading composed off the session's task is dropped once another
    // was published after it began, or a later settings change began, and what the binding keeps,
    // which a mark off the session's task reads as the task last left it.
    published: Arc<Mutex<PublishedReadings>>,
    // Whether the session was last published compacting.
    is_compacting: bool,
}

/// The readings one session published, the settings changes it saw, and what its binding keeps
/// of them and where, as the session's task last left it.
#[derive(Default)]
struct PublishedReadings {
    /// How many readings were published.
    count: u64,
    /// How many settings changes began, the newest one's number.
    settings_generation: u64,
    /// The conversation's fixed start, in tokens, `None` while it is unknown; once known it stays.
    fixed_start_tokens: Option<u64>,
    /// The binding the session runs under and its conversation's home, `None` before its first
    /// binding.
    binding: Option<(RuntimeBindingId, CodexConversationHome)>,
}

impl PublishedReadings {
    // What is known of the session's context reading: its fixed start.
    fn kept_context(&self) -> CodexKeptContext {
        CodexKeptContext {
            fixed_start_tokens: self.fixed_start_tokens,
        }
    }
}

/// What a reading composed off the session's task began from: the readings published then and
/// the settings change it was composed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LateReading {
    published_before: u64,
    settings_generation: u64,
}

/// What a binding's recovery data `runtime_metadata` kept of its conversation's context reading;
/// each part it kept none of is `None`.
pub(crate) fn read_codex_kept_context(runtime_metadata: &Map<String, Value>) -> CodexKeptContext {
    CodexKeptContext {
        fixed_start_tokens: runtime_metadata
            .get(FIXED_START_TOKENS_KEY)
            .and_then(Value::as_u64),
    }
}

// A conversation's recovery data: what is known of its context reading, and the home that holds
// it.
fn compose_recovery_data(
    kept: &CodexKeptContext,
    home: CodexConversationHome,
) -> Map<String, Value> {
    let mut runtime_metadata = Map::new();
    if let Some(tokens) = kept.fixed_start_tokens {
        runtime_metadata.insert(FIXED_START_TOKENS_KEY.to_owned(), Value::from(tokens));
    }
    home.keep_in(&mut runtime_metadata);
    runtime_metadata
}

impl CodexSessionContextReadings {
    /// No reading published yet for `session_id`, whose reading starts as `context_start` says.
    pub(crate) fn new(session_id: SessionId, context_start: CodexContextStart) -> Self {
        let (kept, resumed_with) = match context_start {
            CodexContextStart::FirstRequest => (CodexKeptContext::default(), None),
            CodexContextStart::Kept(kept) => (kept.clone(), Some(kept)),
        };
        Self {
            session_id,
            notes_first_request: resumed_with.is_none(),
            resumed_with,
            kept_on: Arc::default(),
            binding_writes: Arc::default(),
            published_for: None,
            published: Arc::new(Mutex::new(PublishedReadings {
                fixed_start_tokens: kept.fixed_start_tokens,
                ..PublishedReadings::default()
            })),
            is_compacting: false,
        }
    }

    /// The recovery data of `record`'s conversation: what is known of its context reading, and
    /// the record's home.
    pub(crate) fn recovery_data(&self, record: &CodexSessionRecord) -> Map<String, Value> {
        compose_recovery_data(
            &self.kept_context(),
            CodexConversationHome::of_service(record.service.home()),
        )
    }

    /// Keeps what is known of the session's context reading and `home` on its first binding
    /// `binding_id` in the bind's own write, where either is there to keep, marked like every
    /// other keep and written under the same one write at a time, so the next usage report does
    /// not write it again and a mark made off the session's task meanwhile lands after it. Fails
    /// as the write does, the binding left unmarked and no longer noted as the session's.
    pub(crate) async fn keep_on_first_binding(
        &self,
        bindings: &dyn RuntimeBindingWriter,
        binding_id: &RuntimeBindingId,
        home: CodexConversationHome,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        // Held from before the mark, so a write marked off the session's task after it lands after.
        let _writing = self.binding_writes.lock().await;
        let noted_before = lock(&self.published)
            .binding
            .replace((binding_id.clone(), home));
        // Marked before the write is composed, so the write holds at least what the mark names.
        mark_kept_context(&self.published, &self.kept_on);
        let runtime_metadata = compose_recovery_data(&self.kept_context(), home);
        if runtime_metadata.is_empty() {
            return Ok(());
        }
        let written = bindings
            .keep_recovery_data(binding_id.clone(), runtime_metadata)
            .await;
        if written.is_err() {
            // The bind is undone, so no mark names its binding and a write queued on it skips.
            lock(&self.published).binding = noted_before;
            let mut kept_on = lock(&self.kept_on);
            if kept_on
                .as_ref()
                .is_some_and(|(marked_binding, _)| marked_binding == binding_id)
            {
                *kept_on = None;
            }
        }
        written
    }

    /// Publishes the reading of one usage report of the session's own conversation, whose
    /// conversation's first request also sets the fixed start, and keeps what changed of the
    /// reading on the session's binding.
    pub(crate) fn publish_report(
        &mut self,
        parts: &CodexDriverParts,
        record: &mut CodexSessionRecord,
        reading: &CodexContextWindowReading,
    ) {
        self.note_fixed_start(reading);
        if let WindowTelemetry::Counted {
            window_max_tokens, ..
        } = reading.window
        {
            record.thread_settings.compaction.reported_window = Some(window_max_tokens);
        }
        record.thread_settings.compaction.fixed_start_tokens = self.fixed_start_tokens();
        let selection = CatalogSelection::current(&record.service);
        let (settings, _) = CodexReadingSettings::of(parts, record, selection.as_ref());
        let bound = settings.compaction.bound(
            settings.window.as_ref(),
            settings.requested_window,
            settings.calibrated_limit_tokens,
        );
        if bound
            .as_ref()
            .is_some_and(|bound| bound.token_limit != settings.compaction.token_limit)
        {
            parts.config_forks.owe(record);
        }
        if let Some(publisher) = parts.ports.context_readings.port().map(Arc::clone)
            && let Some(composed) =
                compose_report_reading(self.session_id, reading, bound.map(|bound| bound.reading))
        {
            let position = reading.turn_id.as_ref().map_or_else(
                || Some(record.turn_boundaries.len()),
                |turn| {
                    record
                        .turn_boundaries
                        .iter()
                        .rposition(|id| id == turn)
                        .map(|index| index + 1)
                },
            );
            publish_counted(&self.published, None, || {
                publisher.publish_context_reading(composed, position);
            });
        }
        self.published_for = Some(settings);
        self.keep_context(parts, record);
    }

    /// Invalidates any late pre-cut read, then restores the surviving report. The session task
    /// holds later reports until the restored one is in place.
    pub(crate) async fn restore_after_cut(&self, parts: &CodexDriverParts, kept_turns: usize) {
        lock(&self.published).settings_generation += 1;
        if let Some(publisher) = parts.ports.context_readings.port().map(Arc::clone) {
            publisher
                .restore_after_cut(self.session_id, kept_turns)
                .await;
        }
    }

    /// Publishes whether a compaction runs on the session's conversation, `is_compacting`, where
    /// it is not what was last published.
    pub(crate) fn publish_compacting(&mut self, parts: &CodexDriverParts, is_compacting: bool) {
        if self.is_compacting == is_compacting {
            return;
        }
        // Before the reading's owner registers there is no one to tell.
        let Some(publisher) = parts.ports.context_readings.port() else {
            return;
        };
        publisher.publish_compacting(self.session_id, is_compacting);
        self.is_compacting = is_compacting;
    }

    /// Publishes a settings reading, with no usage, as the session opens and when its model,
    /// window or calibrated limit is not the one its last reading was composed for, its window
    /// read from the service's catalog off the session's task where none is cached yet.
    pub(crate) fn publish_settings_change(
        &mut self,
        parts: &CodexDriverParts,
        record: &mut CodexSessionRecord,
    ) {
        // A new binding carries what its run started from, so it takes what is known now.
        if self.note_binding(record) {
            self.keep_marked_context(parts);
        }
        let selection = CatalogSelection::current(&record.service);
        let (mut settings, cached) = CodexReadingSettings::of(parts, record, selection.as_ref());
        if self.published_for.as_ref() == Some(&settings) {
            return;
        }
        self.published_for = Some(settings.clone());
        let settings_generation = {
            let mut published = lock(&self.published);
            published.settings_generation += 1;
            published.settings_generation
        };
        let publisher = parts.ports.context_readings.port().map(Arc::clone);
        let session_id = self.session_id;
        let measured = settings.calibrated_limit_tokens.is_some();
        if cached {
            let Some((composed, limit)) =
                compose_settings_reading(session_id, &settings, self.fixed_start_tokens())
            else {
                return;
            };
            // A calibration can settle between turns. Move an explicit setting to the new
            // stop without waiting for another usage report.
            if measured
                && composed.compaction.is_some()
                && limit != record.thread_settings.compaction.token_limit
            {
                parts.config_forks.owe(record);
            }
            if let Some(publisher) = publisher {
                publish_counted(&self.published, None, || {
                    publisher.publish_settings_reading(composed);
                });
                self.keep_context(parts, record);
            }
            return;
        }
        let Some(publisher) = publisher else {
            return;
        };
        let late = LateReading {
            published_before: lock(&self.published).count,
            settings_generation,
        };
        let published = Arc::clone(&self.published);
        let model_windows = Arc::clone(&parts.model_windows);
        let service = Arc::clone(&record.service);
        let kept_on = Arc::clone(&self.kept_on);
        let binding_writes = Arc::clone(&self.binding_writes);
        let runtime_bindings = Arc::clone(&parts.runtime_bindings);
        parts.tasks.spawn(async move {
            let windows = model_windows.read(&service, selection.as_ref(), None).await;
            if let Some((latest, limit)) = model_windows.session(
                &service,
                selection.as_ref(),
                &settings.model,
                settings.requested_window,
            ) {
                if !Arc::ptr_eq(&latest, &windows) {
                    return;
                }
                settings.calibrated_limit_tokens = limit;
            }
            if selection
                .as_ref()
                .is_some_and(|selected| !selected.is_current(&service))
            {
                return;
            }
            // Read as the session's task left it, since a report may have set it meanwhile.
            settings.window = windows.get(&settings.model).copied();
            let fixed_start_tokens = lock(&published).fixed_start_tokens;
            if let Some((composed, _)) =
                compose_settings_reading(session_id, &settings, fixed_start_tokens)
                && publish_counted(&published, Some(late), || {
                    publisher.publish_settings_reading(composed);
                })
                && let Some((marked, home)) = mark_kept_context(&published, &kept_on)
            {
                let runtime_metadata = compose_recovery_data(&marked.1, home);
                write_kept_context(
                    &kept_on,
                    &binding_writes,
                    runtime_bindings.as_ref(),
                    session_id,
                    marked,
                    runtime_metadata,
                )
                .await;
            }
        });
    }

    // Takes the fixed start from a new conversation's first request, never from a later one or
    // from a resumed conversation's.
    fn note_fixed_start(&self, reading: &CodexContextWindowReading) {
        if self.notes_first_request && reading.is_conversation_start {
            let mut published = lock(&self.published);
            published.fixed_start_tokens = published.fixed_start_tokens.or(reading.breakdown.input);
        }
    }

    // The session's fixed start, in tokens, `None` while it is unknown.
    fn fixed_start_tokens(&self) -> Option<u64> {
        lock(&self.published).fixed_start_tokens
    }

    // Notes the binding `record` runs under and its conversation's home, where every mark reads
    // them, so a mark made off the session's task names the binding the session is on now;
    // answers whether either changed. A resumed conversation's first binding is written as a copy
    // of the binding it resumed from, recovery data included, so what that kept is marked as kept
    // there and never written before the copy exists.
    fn note_binding(&mut self, record: &CodexSessionRecord) -> bool {
        let home = CodexConversationHome::of_service(record.service.home());
        let mut published = lock(&self.published);
        let noted = published
            .binding
            .as_ref()
            .map(|(binding_id, noted_home)| (binding_id, *noted_home));
        if noted
            == record
                .binding_id
                .as_ref()
                .map(|binding_id| (binding_id, home))
        {
            return false;
        }
        if noted.is_none()
            && let (Some(binding_id), Some(kept)) = (&record.binding_id, self.resumed_with.take())
        {
            *lock(&self.kept_on) = Some((binding_id.clone(), kept));
        }
        published.binding = record
            .binding_id
            .clone()
            .map(|binding_id| (binding_id, home));
        true
    }

    // What is known of the session's context reading, as its binding keeps it.
    fn kept_context(&self) -> CodexKeptContext {
        lock(&self.published).kept_context()
    }

    // Keeps what is known of the session's context reading on the binding `record` runs under
    // once per change, as `keep_marked_context` writes it.
    fn keep_context(&mut self, parts: &CodexDriverParts, record: &CodexSessionRecord) {
        self.note_binding(record);
        self.keep_marked_context(parts);
    }

    // Keeps what is known of the session's context reading on the binding last noted, where it is
    // not marked there already, off the session's task, as `write_kept_context` writes it.
    fn keep_marked_context(&self, parts: &CodexDriverParts) {
        let Some((marked, home)) = mark_kept_context(&self.published, &self.kept_on) else {
            return;
        };
        // The write replaces the recovery data whole, so it keeps the conversation's home too.
        let runtime_metadata = compose_recovery_data(&marked.1, home);
        let kept_on = Arc::clone(&self.kept_on);
        let binding_writes = Arc::clone(&self.binding_writes);
        let runtime_bindings = Arc::clone(&parts.runtime_bindings);
        let session_id = self.session_id;
        parts.tasks.spawn(async move {
            write_kept_context(
                &kept_on,
                &binding_writes,
                runtime_bindings.as_ref(),
                session_id,
                marked,
                runtime_metadata,
            )
            .await;
        });
    }
}

// Marks in `kept_on` what the session's binding is to keep, all of it read from `published` under
// its lock, so the marks follow the publish order and name the binding and fixed start the
// session's task last left; answers the mark with the home its write keeps, `None` where that is
// marked already, nothing is known, or there is no binding yet.
fn mark_kept_context(
    published: &Mutex<PublishedReadings>,
    kept_on: &Mutex<Option<KeptMark>>,
) -> Option<(KeptMark, CodexConversationHome)> {
    let published = lock(published);
    let (binding_id, home) = published.binding.clone()?;
    let kept = published.kept_context();
    if kept == CodexKeptContext::default() {
        return None;
    }
    let marked = (binding_id, kept);
    let mut kept_on = lock(kept_on);
    if kept_on.as_ref() == Some(&marked) {
        return None;
    }
    *kept_on = Some(marked.clone());
    Some((marked, home))
}

// Writes `runtime_metadata`, the recovery data of `marked`, to its binding, one write at a time
// under `binding_writes` and skipped once a newer mark is in `kept_on`, so the newest lands last.
// A failed write is logged and unmarked, so the next usage report tries again.
async fn write_kept_context(
    kept_on: &Mutex<Option<KeptMark>>,
    binding_writes: &tokio::sync::Mutex<()>,
    runtime_bindings: &dyn RuntimeBindingWriter,
    session_id: SessionId,
    marked: KeptMark,
    runtime_metadata: Map<String, Value>,
) {
    let _writing = binding_writes.lock().await;
    let is_newest = lock(kept_on).as_ref() == Some(&marked);
    if !is_newest {
        return;
    }
    if let Err(error) = runtime_bindings
        .keep_recovery_data(marked.0.clone(), runtime_metadata)
        .await
    {
        tracing::warn!(
            error = &*error as &(dyn std::error::Error + 'static),
            %session_id,
            "a codex session's context reading could not be kept on its binding"
        );
        let mut kept_on = lock(kept_on);
        if kept_on.as_ref() == Some(&marked) {
            *kept_on = None;
        }
    }
}

impl CodexReadingSettings {
    // Current settings and whether their catalog is already cached.
    fn of(
        parts: &CodexDriverParts,
        record: &CodexSessionRecord,
        selection: Option<&CatalogSelection>,
    ) -> (Self, bool) {
        let model = record.thread_settings.model.clone();
        let compaction = record.thread_settings.compaction;
        let requested_window = compaction
            .config
            .requested_window(record.thread_settings.model_context_window);
        let (windows, calibrated_limit_tokens) = parts
            .model_windows
            .session(&record.service, selection, &model, requested_window)
            .map_or((None, None), |(windows, limit)| (Some(windows), limit));
        (
            Self {
                compaction,
                calibrated_limit_tokens,
                window: windows.as_ref().and_then(|rows| rows.get(&model)).copied(),
                model,
                requested_window,
            },
            windows.is_some(),
        )
    }
}

// Publishes a reading through `publish` and counts it, unless it is `late` and a reading was
// published since, which it would otherwise replace with an older view, or a later settings change
// began; answers whether it published.
fn publish_counted(
    published: &Mutex<PublishedReadings>,
    late: Option<LateReading>,
    publish: impl FnOnce(),
) -> bool {
    let mut published = lock(published);
    if late.is_some_and(|late| {
        late.published_before != published.count
            || late.settings_generation != published.settings_generation
    }) {
        return false;
    }
    published.count += 1;
    publish();
    true
}

// The reading of one usage report, `None` for a report that names no window.
fn compose_report_reading(
    session_id: SessionId,
    reading: &CodexContextWindowReading,
    compaction: Option<SessionCompactionBound>,
) -> Option<SessionContextReading> {
    let WindowTelemetry::Counted {
        window_used_tokens,
        window_max_tokens,
        ..
    } = reading.window
    else {
        return None;
    };
    let breakdown = reading.breakdown;
    let count = |tokens: Option<u64>| SafeInt::<0>::new(tokens.unwrap_or(0));
    let usage = SessionContextUsage::Measured {
        exceeded: None,
        used_tokens: SafeInt::new(window_used_tokens)?,
        used_percent: Percent::new(share_percent(window_used_tokens, window_max_tokens))?,
        breakdown: SessionContextBreakdown::Totals {
            categories: None,
            cached_input_tokens: count(breakdown.cached_input)?,
            input_tokens: count(breakdown.input)?,
            output_tokens: count(breakdown.output)?,
            reasoning_tokens: count(breakdown.reasoning_output)?,
        },
    };
    Some(SessionContextReading {
        session_id,
        provider: DESCRIPTOR.provider_id(),
        window_tokens: Some(SafeInt::new(window_max_tokens)?),
        compaction,
        usage: Some(usage),
        is_compacting: false,
    })
}

// The settings reading and any token limit needed to apply it. A model with no window
// has no reading until a usage report supplies one.
fn compose_settings_reading(
    session_id: SessionId,
    settings: &CodexReadingSettings,
    fixed_start_tokens: Option<u64>,
) -> Option<(SessionContextReading, Option<u64>)> {
    let model = settings.window.as_ref();
    let usable_window = settings.compaction.reported_window.or_else(|| {
        if settings.compaction.config.await_usage {
            return None;
        }
        model?.usable_window(settings.requested_window)
    })?;
    let compaction = CodexCompactionSettings {
        fixed_start_tokens,
        ..settings.compaction
    }
    .bound(
        model,
        settings.requested_window,
        settings.calibrated_limit_tokens,
    );
    let limit = compaction.as_ref().and_then(|bound| bound.token_limit);
    Some((
        SessionContextReading {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            window_tokens: Some(SafeInt::new(usable_window)?),
            compaction: compaction.map(|bound| bound.reading),
            usage: None,
            is_compacting: false,
        },
        limit,
    ))
}
