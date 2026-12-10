//! A Codex session's context reading: the usable window, the last request's totals against it and
//! the compaction stops. A usage report of the session's own conversation gives the window and
//! the totals; before the first report, and again whenever the session's model or window changes,
//! the reading carries no usage and its window comes from Codex's catalog. The top stop is where
//! Codex compacts, the limit the calibration measured, else Codex's own default point; the bottom
//! stop is the session's fixed start, its conversation's first request's input, plus a tenth of
//! the window. The fixed start and the model and window the last reading was composed for are kept
//! on the session's binding, so a resume reads them back: a resumed conversation on the same model
//! and window publishes nothing until Codex reports its usage, and the reading the daemon kept
//! stands meanwhile.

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
use sidekicks_provider::driver::context_window::{BOTTOM_STOP_HEADROOM_PERCENT, share_percent};
use sidekicks_provider::port::context_reading_publisher::ContextReadingPublisher;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::usage_delta_accountant::WindowTelemetry;
use sidekicks_std::mutex_lock::lock;

use crate::lifecycle::CodexDriverParts;
use crate::model_windows::{
    CODEX_DEFAULT_COMPACTION_PERCENT, CODEX_DEFAULT_USABLE_PERCENT, CodexModelWindows,
};
use crate::notification_routing::CodexContextWindowReading;
use crate::service::home::CodexConversationHome;
use crate::session::state::CodexSessionRecord;

/// The key of a binding's recovery data that keeps its conversation's fixed start, in tokens.
const FIXED_START_TOKENS_KEY: &str = "contextFixedStartTokens";

/// The key of a binding's recovery data that keeps the model the last reading was composed for.
const READING_MODEL_KEY: &str = "contextReadingModel";

/// The key of a binding's recovery data that keeps the window, in tokens, the last reading was
/// composed for; absent for the model's default window.
const READING_WINDOW_KEY: &str = "contextReadingWindow";

/// What a context reading is composed from beyond its window and usage, in tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CodexContextStops {
    /// Where Codex compacts: the calibrated limit, else the catalog's default point, `None` while
    /// neither is known.
    compaction_limit_tokens: Option<u64>,
    /// The session's fixed start, `None` while it is unknown.
    fixed_start_tokens: Option<u64>,
}

/// The model and chosen window a reading is composed for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexReadingSettings {
    model: String,
    requested_window: Option<u64>,
}

/// What a conversation's binding keeps of its context reading, which a resume reads back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexKeptContext {
    /// The conversation's fixed start, in tokens, `None` while it is unknown.
    fixed_start_tokens: Option<u64>,
    /// The model and window the session's last reading was composed for, `None` before one.
    reading_settings: Option<CodexReadingSettings>,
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
/// usage at its start and on each change of its model or window.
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
    // The model and window the last reading was composed for, or is being composed for off the
    // session's task; on a resumed conversation, the ones its binding kept, so a resume on them
    // publishes nothing over the reading the daemon kept.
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
    /// The model and window the last published reading was composed for; on a resumed
    /// conversation, before any, the ones its binding kept.
    settings: Option<CodexReadingSettings>,
    /// The conversation's fixed start, in tokens, `None` while it is unknown; once known it stays.
    fixed_start_tokens: Option<u64>,
    /// The binding the session runs under and its conversation's home, `None` before its first
    /// binding.
    binding: Option<(RuntimeBindingId, CodexConversationHome)>,
}

impl PublishedReadings {
    // What is known of the session's context reading: its fixed start, and the settings of the
    // last reading published, never of one only begun.
    fn kept_context(&self) -> CodexKeptContext {
        CodexKeptContext {
            fixed_start_tokens: self.fixed_start_tokens,
            reading_settings: self.settings.clone(),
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
        reading_settings: runtime_metadata
            .get(READING_MODEL_KEY)
            .and_then(Value::as_str)
            .map(|model| CodexReadingSettings {
                model: model.to_owned(),
                requested_window: runtime_metadata
                    .get(READING_WINDOW_KEY)
                    .and_then(Value::as_u64),
            }),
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
    if let Some(settings) = &kept.reading_settings {
        runtime_metadata.insert(
            READING_MODEL_KEY.to_owned(),
            Value::from(settings.model.clone()),
        );
        if let Some(window) = settings.requested_window {
            runtime_metadata.insert(READING_WINDOW_KEY.to_owned(), Value::from(window));
        }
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
            published_for: kept.reading_settings.clone(),
            published: Arc::new(Mutex::new(PublishedReadings {
                settings: kept.reading_settings,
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
        record: &CodexSessionRecord,
        reading: &CodexContextWindowReading,
    ) {
        self.note_fixed_start(reading);
        let settings = CodexReadingSettings::of(record);
        self.published_for = Some(settings.clone());
        // Before the reading's owner registers there is no one to tell.
        if let Some(publisher) = parts.ports.context_readings.port().map(Arc::clone) {
            let windows = parts.model_windows.cached(&record.service);
            let stops = CodexContextStops {
                compaction_limit_tokens: read_compaction_limit(
                    parts,
                    record,
                    &settings,
                    windows.as_deref(),
                ),
                fixed_start_tokens: self.fixed_start_tokens(),
            };
            if let Some(composed) = compose_report_reading(self.session_id, reading, stops) {
                publish_counted(
                    &self.published,
                    None,
                    publisher.as_ref(),
                    composed,
                    settings,
                );
            }
        }
        self.keep_context(parts, record);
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

    /// Publishes a reading with no usage when the session's model or window is not the one its
    /// last reading was composed for, on a resumed conversation the one its binding kept, its
    /// window read from the service's catalog off the session's task where none is cached yet,
    /// and keeps the settings of the reading it published on the session's binding.
    pub(crate) fn publish_settings_change(
        &mut self,
        parts: &CodexDriverParts,
        record: &CodexSessionRecord,
    ) {
        // A new binding carries what its run started from, so it takes what is known now.
        if self.note_binding(record) {
            self.keep_marked_context(parts);
        }
        let settings = CodexReadingSettings::of(record);
        if self.published_for.as_ref() == Some(&settings) {
            return;
        }
        self.published_for = Some(settings.clone());
        let settings_generation = {
            let mut published = lock(&self.published);
            published.settings_generation += 1;
            published.settings_generation
        };
        let Some(publisher) = parts.ports.context_readings.port().map(Arc::clone) else {
            return;
        };
        let calibrated = parts.compaction_limits.limit(
            &record.service,
            &settings.model,
            settings.requested_window,
        );
        let session_id = self.session_id;
        let compose = move |windows: &CodexModelWindows, fixed_start_tokens: Option<u64>| {
            compose_settings_reading(
                session_id,
                windows,
                &settings,
                calibrated,
                fixed_start_tokens,
            )
            .map(|composed| (composed, settings.clone()))
        };
        if let Some(windows) = parts.model_windows.cached(&record.service) {
            let fixed_start_tokens = self.fixed_start_tokens();
            if let Some((composed, settings)) = compose(&windows, fixed_start_tokens) {
                publish_counted(
                    &self.published,
                    None,
                    publisher.as_ref(),
                    composed,
                    settings,
                );
                self.keep_context(parts, record);
            }
            return;
        }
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
            let windows = model_windows.read(&service).await;
            // Read as the session's task left it, since a report may have set it meanwhile.
            let fixed_start_tokens = lock(&published).fixed_start_tokens;
            if let Some((composed, settings)) = compose(&windows, fixed_start_tokens)
                && publish_counted(
                    &published,
                    Some(late),
                    publisher.as_ref(),
                    composed,
                    settings,
                )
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
    fn of(record: &CodexSessionRecord) -> Self {
        Self {
            model: record.thread_settings.model.clone(),
            requested_window: record.thread_settings.model_context_window,
        }
    }
}

// Where Codex compacts the session: the limit calibrated for its build, model and window, else
// the catalog's default point.
fn read_compaction_limit(
    parts: &CodexDriverParts,
    record: &CodexSessionRecord,
    settings: &CodexReadingSettings,
    windows: Option<&CodexModelWindows>,
) -> Option<u64> {
    parts
        .compaction_limits
        .limit(&record.service, &settings.model, settings.requested_window)
        .or_else(|| {
            windows?
                .get(&settings.model)?
                .default_compaction_limit(settings.requested_window)
        })
}

// Publishes `reading`, composed for `settings`, and counts it and records its settings, unless it
// is `late` and a reading was published since, which it would otherwise replace with an older
// view, or a later settings change began; answers whether it published.
fn publish_counted(
    published: &Mutex<PublishedReadings>,
    late: Option<LateReading>,
    publisher: &dyn ContextReadingPublisher,
    reading: SessionContextReading,
    settings: CodexReadingSettings,
) -> bool {
    let mut published = lock(published);
    if late.is_some_and(|late| {
        late.published_before != published.count
            || late.settings_generation != published.settings_generation
    }) {
        return false;
    }
    published.count += 1;
    published.settings = Some(settings);
    publisher.publish_context_reading(reading);
    true
}

// The reading of one usage report, `None` for a report that names no window.
fn compose_report_reading(
    session_id: SessionId,
    reading: &CodexContextWindowReading,
    stops: CodexContextStops,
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
    let usage = SessionContextUsage {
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
    compose_context_reading(session_id, window_max_tokens, stops, Some(usage))
}

// The reading with no usage of a session on `settings`' model and window, its usable window and
// default point from `windows`; `None` for a model the catalog gives no window.
fn compose_settings_reading(
    session_id: SessionId,
    windows: &CodexModelWindows,
    settings: &CodexReadingSettings,
    calibrated_limit_tokens: Option<u64>,
    fixed_start_tokens: Option<u64>,
) -> Option<SessionContextReading> {
    let window = windows.get(&settings.model)?;
    let usable_window = window.usable_window(settings.requested_window)?;
    let stops = CodexContextStops {
        compaction_limit_tokens: calibrated_limit_tokens
            .or_else(|| window.default_compaction_limit(settings.requested_window)),
        fixed_start_tokens,
    };
    compose_context_reading(session_id, usable_window, stops, None)
}

// The reading against the usable window `window_tokens`. The session's own bound follows the top
// stop and is never its own.
fn compose_context_reading(
    session_id: SessionId,
    window_tokens: u64,
    stops: CodexContextStops,
    usage: Option<SessionContextUsage>,
) -> Option<SessionContextReading> {
    // Codex's default point as a share of the usable window, where the catalog is not known.
    #[expect(
        clippy::cast_precision_loss,
        reason = "both percents are at most 100, which an f64 holds exactly"
    )]
    let default_top_stop =
        CODEX_DEFAULT_COMPACTION_PERCENT as f64 * 100.0 / CODEX_DEFAULT_USABLE_PERCENT as f64;
    let top_stop = stops
        .compaction_limit_tokens
        .map_or(default_top_stop.min(100.0), |limit| {
            share_percent(limit, window_tokens)
        });
    let top_stop_percent = Percent::new(top_stop)?;
    let bottom_stop_percent = stops.fixed_start_tokens.and_then(|fixed_start| {
        let bottom = (share_percent(fixed_start, window_tokens) + BOTTOM_STOP_HEADROOM_PERCENT)
            .ceil()
            .min(top_stop);
        Percent::new(bottom)
    });
    Some(SessionContextReading {
        session_id,
        window_tokens: SafeInt::<1>::new(window_tokens)?,
        compaction: SessionCompactionBound {
            bound_percent: top_stop_percent,
            top_stop_percent,
            bottom_stop_percent,
            session_override: false,
        },
        usage,
        // The readings' intake stamps the session's compacting state over it.
        is_compacting: false,
    })
}
