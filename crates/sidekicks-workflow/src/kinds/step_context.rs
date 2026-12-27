//! What a running step reads and records: its session, step and run, its params for each item, its
//! secrets, cancel and redaction, the services it runs through, and the log lines, progress and run
//! variables it records for the step's driver to take.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::SecretString;
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowVersionId;
use sidekicks_contracts::workflow::definition::expression_template::param_strings::{
    ParamPath, ParamPathSegment, walk_param_strings,
};
use sidekicks_contracts::workflow::definition::expression_template::{
    TemplateError, TemplatePart, TemplateText, is_literal_param, read_template,
};
use sidekicks_contracts::workflow::run::failures::{
    WorkflowStepTimedOutCause, WorkflowStepTimedOutDetails,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepProcessExit;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::records::{StepRecords, StepRunVariable};
use super::{StepFailure, coded_step_error, uncoded_step_error};
use crate::engine::ports::attached::AttachedCall;
use crate::engine::ports::{
    ApprovedProgram, PortError, StepAdmissionTicket, StepCommand, StepDeclined, StepLaunch,
    StepPayloadArtifacts, StepProcessEnd, StepProcessLauncher, WorkflowNodeKey,
};
use crate::expressions::bindings::ExpressionError;
use crate::expressions::evaluator::{ParamTemplate, StepExpressionsHandle};
use crate::runs::step_action::{
    StepAction, StepActionApproval, StepActionCheck, StepActionVerdict,
};
use crate::secrets::redaction::RunRedaction;
use crate::secrets::resolution::ResolvedStepSecret;

/// A timeout in whole milliseconds, small enough to report exactly on the wire.
pub(crate) fn read_step_timeout(value: Option<&Value>) -> Result<Option<u64>, StepFailure> {
    value
        .map(|value| {
            value
                .as_u64()
                .and_then(SafeInt::<1>::new)
                .map(SafeInt::get)
                .ok_or_else(|| {
                    StepFailure::Failed(Box::new(uncoded_step_error(
                        "The timeout must be a positive whole number of milliseconds.".to_owned(),
                    )))
                })
        })
        .transpose()
}

/// The timeout reported by a step that has used its entire validated millisecond budget.
pub fn step_timeout_error(limit_ms: u64) -> super::WorkflowStepError {
    let details = WorkflowStepTimedOutDetails {
        cause: WorkflowStepTimedOutCause::StepTimeout,
        limit_ms: SafeInt::new(limit_ms).expect("the step timeout was validated before launch"),
    };
    coded_step_error(
        RefusalCode::WorkflowStepTimedOut,
        "The step timed out.".to_owned(),
        serde_json::to_value(details).expect("a timeout holds only a cause and milliseconds"),
        None,
    )
}

/// A step stopped by its own timeout, eligible for retry.
pub(crate) fn step_timed_out(limit_ms: u64) -> StepFailure {
    StepFailure::Failed(Box::new(step_timeout_error(limit_ms)))
}

/// The most log lines a step keeps, 10,000, so a step writing without end holds no more than
/// that in memory; a line past it is counted, not kept, and the log's last line names the count.
pub(crate) const STEP_LOG_LINE_CAP: usize = 10_000;

/// The most bytes one kept log line holds, 4 KiB, cut back to a whole character, so with
/// [`STEP_LOG_LINE_CAP`] a step's log holds at most about 40 MiB.
pub(crate) const STEP_LOG_LINE_BYTE_CAP: usize = 4_096;

/// Why a step's params could not be read or evaluated.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StepParamsError {
    /// A param's template opens a part it never closes, which the save check refuses before a run.
    #[error("the template at {path} is never closed")]
    Unclosed {
        /// Where the template sits.
        path: ParamPath,
        /// The cut's refusal.
        source: TemplateError,
    },
    /// An item's evaluation failed.
    #[error(transparent)]
    Expression(#[from] ExpressionError),
}

/// A node's params as a step reads them: every literal as it stands, and where each `=` template
/// sits, in the order its value comes back from the evaluator.
pub(crate) struct StepParams {
    /// The params with each literal read, shared by every item when no template exists.
    base: Arc<Map<String, Value>>,
    /// Where each template sits, in walk order.
    template_paths: Vec<ParamPath>,
}

impl StepParams {
    /// Reads `params`, walking every string they hold, in arrays and objects too: a literal keeps
    /// its read text (an `=` that opens no part dropped), and each template's path and template are
    /// returned in walk order, the order [`StepParams::fill`] takes their values in. Fails with
    /// [`StepParamsError::Unclosed`] for a template whose part never closes.
    pub(crate) fn read(
        params: &JsonRecord,
        shell_line: Option<&str>,
        kind: &str,
    ) -> Result<(Self, Vec<ParamTemplate>), StepParamsError> {
        let mut base: Map<String, Value> = params
            .as_map()
            .iter()
            .map(|(name, value)| (name.clone(), value.0.clone()))
            .collect();
        let mut template_paths = Vec::new();
        let mut templates = Vec::new();
        let mut fills = Vec::new();
        walk_param_strings(params, |path, text| {
            if is_literal_param(kind, &path.param) {
                return Ok(());
            }
            let template = read_template(text);
            if Some(path.param.as_str()) == shell_line && path.segments.is_empty() {
                // Keep the author's original bytes. Only the launcher renders a shell reference.
                match template {
                    Ok(TemplateText::Expression(template)) => {
                        for part in template.parts() {
                            if let TemplatePart::Expression(text) = part {
                                fills.push(ParamTemplate::command_fill(text));
                            }
                        }
                    }
                    Ok(TemplateText::Literal(_)) => {}
                    Err(source) => {
                        return Err(StepParamsError::Unclosed {
                            path: path.clone(),
                            source,
                        });
                    }
                }
                return Ok(());
            }
            match template {
                Ok(TemplateText::Literal(literal)) => {
                    if literal.len() != text.len() {
                        *value_at(&mut base, path) = Value::String(literal.to_owned());
                    }
                }
                Ok(TemplateText::Expression(template)) => {
                    template_paths.push(path.clone());
                    templates.push(ParamTemplate::from(&template));
                }
                Err(source) => {
                    return Err(StepParamsError::Unclosed {
                        path: path.clone(),
                        source,
                    });
                }
            }
            Ok(())
        })?;
        templates.extend(fills);
        Ok((
            Self {
                base: Arc::new(base),
                template_paths,
            },
            templates,
        ))
    }

    /// The params with `values`, one per template in the order [`StepParams::read`] returned them,
    /// each put at its template's path.
    pub(crate) fn fill(&self, values: Vec<Value>) -> Map<String, Value> {
        let mut filled = Map::clone(&self.base);
        for (path, value) in self.template_paths.iter().zip(values) {
            *value_at(&mut filled, path) = value;
        }
        filled
    }
}

/// The value at `path` in `params`, a path the walk of these params gave.
fn value_at<'params>(
    params: &'params mut Map<String, Value>,
    path: &ParamPath,
) -> &'params mut Value {
    let mut value = params
        .get_mut(&path.param)
        .expect("the path was read from these params");
    for segment in &path.segments {
        value = match segment {
            ParamPathSegment::Key(key) => value.get_mut(key.as_str()),
            ParamPathSegment::Index(index) => value.get_mut(*index),
        }
        .expect("the path was read from these params");
    }
    value
}

/// Keeps a launch refusal's workflow code and details when a step reports it.
pub(super) fn process_failure(error: PortError) -> StepFailure {
    if let Some(declined) = error.downcast_ref::<StepDeclined>() {
        return StepFailure::Declined {
            words: declined.words.clone(),
            at: declined.at.clone(),
        };
    }
    let failure = match error.downcast::<DomainError>() {
        Ok(error) if error.code.as_str().starts_with("workflow.") => coded_step_error(
            error.code,
            error.message,
            Value::Object(*error.detail.unwrap_or_default()),
            None,
        ),
        Ok(error) => uncoded_step_error(error.message),
        Err(error) => uncoded_step_error(error.to_string()),
    };
    StepFailure::Failed(Box::new(failure))
}

/// What a running step reads and records. The step's driver holds it while the executor runs, and
/// takes its records when woken and when the step ends.
#[expect(dead_code, reason = "the kinds' executors, which read it")]
pub(crate) struct StepContext {
    /// A tool call shares its caller's execution index and needs independent command receipts.
    pub(crate) tool_call: Option<Arc<AttachedCall>>,
    file_writes: crate::engine::files::WorkflowFileWrites,
    written_paths: Mutex<Vec<PathBuf>>,
    /// The daemon stopped before a call ended. Keep the running row for recovery.
    pub(crate) is_stopping: AtomicBool,
    /// The session the run lives in.
    pub(crate) session_id: SessionId,
    /// The step.
    pub(crate) step: WorkflowStepKey,
    /// The immutable version whose installed code this step runs.
    pub(crate) workflow_version_id: WorkflowVersionId,
    /// The node as the memory gate knows it, which an agent step's request and a process step's
    /// peak read are keyed on.
    pub(crate) node_key: WorkflowNodeKey,
    /// The node's name.
    pub(crate) node_name: NonEmptyText,
    /// The loop's run index, `$runIndex`.
    pub(crate) run_index: u64,
    /// The earlier batch when the step continues an item loop.
    pub(crate) loop_batch: Option<super::flow::loop_items::LoopBatch>,
    /// The run's level.
    pub(crate) permission_level: PermissionLevel,
    /// The folder the run works in.
    pub(crate) working_folder: PathBuf,
    /// Where this step runs and resolves local paths.
    pub(crate) place: Option<sidekicks_contracts::place::Place>,
    /// The attached project whose server bindings this step may use.
    pub(crate) project: Option<sidekicks_contracts::project::ProjectId>,
    /// The workflow's provider as the run started, whose sandbox and shell its command steps use;
    /// `None` when the workflow names none, which a start allows only when no step runs in a
    /// sandbox.
    pub(crate) provider: Option<ProviderId>,
    /// The machine and project environment the run started with.
    pub(crate) environment_rows: Arc<[EnvironmentRow]>,
    /// The secrets the node's sensitive params resolved to.
    pub(crate) secrets: Vec<ResolvedStepSecret>,
    /// The step's cancel.
    pub(crate) cancel: CancellationToken,
    /// The run's redaction, which scrubs every record the step writes.
    pub(crate) redaction: Arc<RunRedaction>,
    /// The step's place at the memory gate, which a script or quick step reports its peak
    /// through; `None` for a step the gate does not weigh.
    pub(crate) admission: Option<Arc<dyn StepAdmissionTicket>>,
    /// The check a step's action passes before it runs.
    pub(crate) step_actions: Arc<dyn StepActionApproval>,
    /// The launcher of the processes the step runs.
    pub(crate) processes: Arc<dyn StepProcessLauncher>,
    /// The store of the step's payloads too large to carry inline.
    pub(crate) payloads: Arc<dyn StepPayloadArtifacts>,
    /// The daemon's HTTP client.
    pub(crate) http: reqwest::Client,
    /// Checks the checkout around work performed outside the engine.
    pub(crate) process_captures: Arc<dyn crate::engine::ports::ProcessCaptures>,
    /// Live bindings and session tool connections.
    pub(crate) tool_calls: Arc<dyn crate::engine::ports::tool_call::StepToolCaller>,
    /// Whether each MCP item must check its receipt before preparing a new call.
    pub(crate) recovering_tool: bool,
    /// The run's page in its session.
    pub(crate) page: Arc<dyn crate::engine::ports::browser::WorkflowPage>,
    /// The node's params.
    params: StepParams,
    /// The step's templates open on the expression thread, `None` when its params hold none.
    expressions: Option<StepExpressionsHandle>,
    /// The input item a per-item call's item 0 stands for, so its params evaluate over its own
    /// item; 0 for a step run once over all its items.
    item_call_offset: AtomicUsize,
    /// Whether the executor will run another item while holding this call's results.
    pub(super) has_next_item: AtomicBool,
    /// Output retained across sequential Code calls on this step.
    pub(super) code_output_bytes: AtomicU64,
    /// The log lines the step wrote, kept or not, which [`STEP_LOG_LINE_CAP`] is held against.
    log_lines_written: AtomicUsize,
    /// What the step recorded since the step's driver last took it.
    records: Mutex<StepRecords>,
    /// Woken when the step marks progress.
    recorded: Notify,
}

/// What a step's context is built from: its public members, its node's params and its templates
/// open on the expression thread.
pub(crate) struct StepContextParts {
    /// Where the daemon records its own file writes for the watcher.
    pub(crate) file_writes: crate::engine::files::WorkflowFileWrites,
    /// The session the run lives in.
    pub(crate) session_id: SessionId,
    /// The step.
    pub(crate) step: WorkflowStepKey,
    /// The immutable version whose installed code this step runs.
    pub(crate) workflow_version_id: WorkflowVersionId,
    /// The node as the memory gate knows it, which an agent step's request and a process step's
    /// peak read are keyed on.
    pub(crate) node_key: WorkflowNodeKey,
    /// The node's name.
    pub(crate) node_name: NonEmptyText,
    /// The loop's run index, `$runIndex`.
    pub(crate) run_index: u64,
    /// The earlier batch when the step continues an item loop.
    pub(crate) loop_batch: Option<super::flow::loop_items::LoopBatch>,
    /// The run's level.
    pub(crate) permission_level: PermissionLevel,
    /// The folder the run works in.
    pub(crate) working_folder: PathBuf,
    /// Where this step runs and resolves local paths.
    pub(crate) place: Option<sidekicks_contracts::place::Place>,
    /// The attached project whose server bindings this step may use.
    pub(crate) project: Option<sidekicks_contracts::project::ProjectId>,
    /// The workflow's provider as the run started, whose sandbox and shell its command steps use;
    /// `None` when the workflow names none, which a start allows only when no step runs in a
    /// sandbox.
    pub(crate) provider: Option<ProviderId>,
    /// The machine and project environment the run started with.
    pub(crate) environment_rows: Arc<[EnvironmentRow]>,
    /// The secrets the node's sensitive params resolved to.
    pub(crate) secrets: Vec<ResolvedStepSecret>,
    /// The step's cancel.
    pub(crate) cancel: CancellationToken,
    /// The run's redaction, which scrubs every record the step writes.
    pub(crate) redaction: Arc<RunRedaction>,
    /// The step's place at the memory gate, which a script or quick step reports its peak
    /// through; `None` for a step the gate does not weigh.
    pub(crate) admission: Option<Arc<dyn StepAdmissionTicket>>,
    /// The check a step's action passes before it runs.
    pub(crate) step_actions: Arc<dyn StepActionApproval>,
    /// The launcher of the processes the step runs.
    pub(crate) processes: Arc<dyn StepProcessLauncher>,
    /// The store of the step's payloads too large to carry inline.
    pub(crate) payloads: Arc<dyn StepPayloadArtifacts>,
    /// The daemon's HTTP client.
    pub(crate) http: reqwest::Client,
    /// Checks the checkout around work performed outside the engine.
    pub(crate) process_captures: Arc<dyn crate::engine::ports::ProcessCaptures>,
    /// Live bindings and session tool connections.
    pub(crate) tool_calls: Arc<dyn crate::engine::ports::tool_call::StepToolCaller>,
    /// Whether each MCP item must check its receipt before preparing a new call.
    pub(crate) recovering_tool: bool,
    /// The run's page in its session.
    pub(crate) page: Arc<dyn crate::engine::ports::browser::WorkflowPage>,
    /// The node's params.
    pub(crate) params: StepParams,
    /// The step's templates open on the expression thread, `None` when its params hold none.
    pub(crate) expressions: Option<StepExpressionsHandle>,
}

impl StepContext {
    /// Registers the absolute path the step is about to write.
    pub(crate) fn record_file_write(&self, path: &std::path::Path) {
        self.file_writes.step_edit(self.step.workflow_run_id, path);
        lock(&self.written_paths).push(path.to_owned());
    }

    /// Persists the step's paths in one write before reporting its outcome.
    pub(crate) async fn save_file_writes(&self) -> Result<(), PortError> {
        let paths = std::mem::take(&mut *lock(&self.written_paths));
        if !paths.is_empty() {
            self.file_writes
                .save(
                    &self.step.workflow_run_id.to_string(),
                    Some(&self.step.node_id),
                    &paths,
                )
                .await?;
        }
        Ok(())
    }

    /// The context built from `parts`, its redaction masking each of its secrets before any record
    /// the step makes.
    pub(crate) fn new(parts: StepContextParts) -> Self {
        let StepContextParts {
            file_writes,
            session_id,
            step,
            node_key,
            workflow_version_id,
            node_name,
            run_index,
            loop_batch,
            permission_level,
            working_folder,
            place,
            project,
            provider,
            environment_rows,
            secrets,
            cancel,
            redaction,
            admission,
            step_actions,
            processes,
            payloads,
            http,
            process_captures,
            tool_calls,
            recovering_tool,
            page,
            params,
            expressions,
        } = parts;
        for secret in &secrets {
            redaction.add_secret(&secret.value);
        }
        Self {
            file_writes,
            is_stopping: AtomicBool::new(false),
            written_paths: Mutex::default(),
            tool_call: None,
            session_id,
            step,
            node_key,
            workflow_version_id,
            node_name,
            run_index,
            loop_batch,
            permission_level,
            working_folder,
            place,
            project,
            provider,
            environment_rows,
            secrets,
            cancel,
            redaction,
            admission,
            step_actions,
            processes,
            payloads,
            http,
            process_captures,
            tool_calls,
            recovering_tool,
            page,
            params,
            expressions,
            item_call_offset: AtomicUsize::new(0),
            has_next_item: AtomicBool::new(false),
            code_output_bytes: AtomicU64::new(0),
            log_lines_written: AtomicUsize::new(0),
            records: Mutex::default(),
            recorded: Notify::new(),
        }
    }

    /// Starts the per-item call over the step's input item `item_index`, so the call's item 0 is
    /// that item when it reads its params.
    pub(crate) fn begin_item_call(&self, item_index: usize, item_count: usize) {
        self.item_call_offset.store(item_index, Ordering::Relaxed);
        self.has_next_item
            .store(item_index + 1 < item_count, Ordering::Relaxed);
    }

    /// The call's position in input order, including the offset of a per-item execution.
    pub(super) fn item_index(&self) -> usize {
        self.item_call_offset.load(Ordering::Relaxed)
    }

    /// Adds the number of emitted elements to this step's array split advisory.
    pub(super) fn record_split(&self, count: usize) {
        *lock(&self.records).split_items.get_or_insert(0) += count;
    }

    /// Reads a setting that determines the graph before any item's expressions run.
    pub(super) fn graph_param(&self, name: &str) -> Option<&Value> {
        self.params.base.get(name)
    }

    /// The node's params for item `item_index` of the items the executor was handed: the one
    /// shared map when they hold no template, else each template evaluated for the item in one
    /// hop. Fails with [`StepParamsError::Expression`] when the evaluation does.
    pub(crate) async fn item_params(
        &self,
        item_index: usize,
    ) -> Result<Arc<Map<String, Value>>, StepParamsError> {
        self.item_params_and_fills(item_index)
            .await
            .map(|(params, _)| params)
    }

    /// Evaluates the item's params and the command's fill values in a single evaluator call.
    pub(super) async fn item_params_and_fills(
        &self,
        item_index: usize,
    ) -> Result<(Arc<Map<String, Value>>, Vec<SecretString>), StepParamsError> {
        let Some(expressions) = &self.expressions else {
            return Ok((Arc::clone(&self.params.base), Vec::new()));
        };
        let offset = self.item_index();
        let mut values = expressions.evaluate_item(offset + item_index).await?;
        let fills = values
            .drain(self.params.template_paths.len()..)
            .map(|value| {
                let Value::String(text) = value else {
                    unreachable!("a command fill always evaluates as joined text")
                };
                SecretString::from(text)
            })
            .collect();
        Ok((Arc::new(self.params.fill(values)), fills))
    }

    /// Records `line` in the step's log, scrubbed of the run's secrets and then cut to
    /// [`STEP_LOG_LINE_BYTE_CAP`], while the step has written fewer than [`STEP_LOG_LINE_CAP`]
    /// lines; past it the line is only counted.
    pub(crate) fn write_log(&self, line: &str) {
        if self.log_lines_written.fetch_add(1, Ordering::Relaxed) >= STEP_LOG_LINE_CAP {
            return;
        }
        // Scrubbed before the cut, since a secret cut short no longer matches its mask.
        let line = self.redaction.scrub(line);
        let kept = &line[..line.floor_char_boundary(STEP_LOG_LINE_BYTE_CAP)];
        lock(&self.records).log_lines.push(kept.to_owned());
    }

    /// Includes lines a bounded executor already discarded in the step's overflow count.
    pub(crate) fn count_unkept_log_lines(&self, count: usize) {
        self.log_lines_written.fetch_add(count, Ordering::Relaxed);
    }

    /// Tracks changes while work runs, including a failed call or one that was canceled.
    pub(crate) async fn capture_process<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        let mut uncovered = None;
        let finish = {
            let run_id = self.step.workflow_run_id;
            match self
                .process_captures
                .begin(self.session_id, self.step.clone(), self.file_writes.clone())
                .await
            {
                Ok(finish) => Some(finish),
                Err(error) => {
                    self.write_log(&format!("File tracking failed. {error}"));
                    // Without a baseline, attribute any contemporaneous change conservatively.
                    uncovered = Some(self.file_writes.step_process(run_id, None));
                    None
                }
            }
        };
        let answer = work.await;
        drop(uncovered);
        if let Some(finish) = finish
            && let Err(error) = finish().await
        {
            self.write_log(&format!("File tracking failed. {error}"));
        }
        answer
    }

    /// Checks the exact program and arguments before any of the step's packages are installed.
    pub(crate) async fn approve_program(
        &self,
        argv: Vec<OsString>,
        temporary_folder: PathBuf,
    ) -> Result<StepCommand, StepFailure> {
        let command = argv
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        self.approve(StepAction::Code {
            command: self.redaction.scrub(&command).into_owned(),
        })
        .await?;
        Ok(StepCommand::Program(ApprovedProgram {
            argv,
            temporary_folder,
        }))
    }

    /// Asks at the run's current level and retains a person's decline as a distinct outcome.
    pub(crate) async fn approve(&self, action: StepAction) -> Result<(), StepFailure> {
        let cancel = if self.tool_call.is_some() {
            self.cancel.child_token()
        } else {
            self.cancel.clone()
        };
        let answer = self.step_actions.check_step_action(StepActionCheck {
            session_id: self.session_id,
            step: self.step.clone(),
            requested_by: self.node_name.clone(),
            action,
            level: self.permission_level,
            provider: self.provider.clone(),
            admission: self.admission.clone(),
            cancel: cancel.clone(),
        });
        let verdict = match &self.tool_call {
            Some(caller) => caller.approve(answer, cancel).await,
            None => answer.await,
        }
        .map_err(process_failure)?;
        match verdict {
            StepActionVerdict::Allowed => Ok(()),
            StepActionVerdict::Declined { words, at } => Err(StepFailure::Declined { words, at }),
            StepActionVerdict::Refused { reason } => {
                Err(StepFailure::Failed(Box::new(uncoded_step_error(reason))))
            }
        }
    }

    /// Approves and runs the step's process, keeping the stderr log and a failed exit.
    pub(crate) async fn launch_process(
        &self,
        command: StepCommand,
        input: Option<Vec<u8>>,
        environment: Vec<(String, SecretString)>,
        timeout_ms: Option<u64>,
    ) -> Result<StepProcessEnd, StepFailure> {
        let result = self
            .launch_process_in(
                self.working_folder.clone(),
                command,
                input,
                environment,
                timeout_ms,
            )
            .await?;
        self.require_success(result)
    }

    /// Runs the command in the selected folder, keeping the exit status available to test reports.
    pub(super) async fn launch_process_in(
        &self,
        working_folder: PathBuf,
        command: StepCommand,
        input: Option<Vec<u8>>,
        environment: Vec<(String, SecretString)>,
        timeout_ms: Option<u64>,
    ) -> Result<StepProcessEnd, StepFailure> {
        let cancel = self.cancel.child_token();
        let process = self
            .processes
            .launch(StepLaunch {
                caller: self.tool_call.clone(),
                session_id: self.session_id,
                step: self.step.clone(),
                requested_by: self.node_name.clone(),
                approval: Arc::clone(&self.step_actions),
                admission: self.admission.clone(),
                provider: self.provider.clone(),
                permission_level: self.permission_level,
                working_folder,
                place: self.place.clone(),
                cancel: cancel.clone(),
                redaction: Arc::clone(&self.redaction),
                environment_rows: Arc::clone(&self.environment_rows),
                command,
                environment,
                input,
            })
            .await
            .map_err(process_failure)?;
        self.mark_progress();
        let observation = if let (Some(ticket), Some(process_id)) =
            (&self.admission, process.local_process_id())
        {
            ticket.observe_process_peak(process_id).await
        } else {
            Ok(())
        };
        let mut finish = process.finish();
        let result = if let Some(limit) = timeout_ms {
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(limit), &mut finish).await
            {
                result.map_err(process_failure)?
            } else {
                cancel.cancel();
                if let Err(failure) = finish.await {
                    let error = sidekicks_ipc::redaction::RedactedError::new(failure.as_ref());
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "waiting for a timed-out workflow command failed"
                    );
                }
                return Err(step_timed_out(limit));
            }
        } else {
            finish.await.map_err(process_failure)?
        };
        observation.map_err(process_failure)?;
        for line in String::from_utf8_lossy(&result.stderr).lines() {
            self.write_log(line);
        }
        Ok(result)
    }

    /// Preserves the process failure and its output for the step's error policy.
    pub(super) fn require_success(
        &self,
        result: StepProcessEnd,
    ) -> Result<StepProcessEnd, StepFailure> {
        let message = match &result.exit {
            WorkflowStepProcessExit::Code(code) if code.exit_code.get() == 0 => return Ok(result),
            WorkflowStepProcessExit::Code(code) => {
                format!("The process exited with code {}.", code.exit_code.get())
            }
            WorkflowStepProcessExit::Signal(signal) => {
                format!("The process ended on {}.", signal.signal.as_str())
            }
        };
        for line in String::from_utf8_lossy(&result.stdout).lines() {
            self.write_log(line);
        }
        Err(StepFailure::Process {
            error: Box::new(uncoded_step_error(message)),
            exit: Box::new(result.exit),
        })
    }

    /// Records that the step made progress.
    pub(crate) fn mark_progress(&self) {
        lock(&self.records).has_progressed = true;
        self.recorded.notify_one();
    }

    /// Sets the run variables `values`, each name and value scrubbed of the run's secrets, which
    /// later runs keep too when `keep`; a name set again takes the later value and keep, so the
    /// last item wins.
    pub(crate) fn set_run_variables(&self, values: Map<String, Value>, keep: bool) {
        let mut records = lock(&self.records);
        for (name, mut value) in values {
            self.redaction.scrub_json(&mut value);
            records.run_variables.insert(
                self.redaction.scrub(&name).into_owned(),
                StepRunVariable {
                    value,
                    is_kept: keep,
                },
            );
        }
    }

    /// Waits until the step marks progress; returns at once when it did since the last wait ended.
    pub(crate) async fn wait_for_records(&self) {
        self.recorded.notified().await;
    }

    /// Takes what the step recorded since the last take, leaving nothing recorded.
    pub(crate) fn take_records(&self) -> StepRecords {
        std::mem::take(&mut *lock(&self.records))
    }

    /// Takes the step's last records when it ends, as [`Self::take_records`] does, with a last log
    /// line naming how many lines the step wrote past [`STEP_LOG_LINE_CAP`] when it did.
    pub(crate) fn finish_records(&self) -> StepRecords {
        let mut records = self.take_records();
        let dropped = self
            .log_lines_written
            .load(Ordering::Relaxed)
            .saturating_sub(STEP_LOG_LINE_CAP);
        if dropped > 0 {
            records
                .log_lines
                .push(format!("{dropped} more log lines were not kept"));
        }
        records
    }
}

/// A context for step `run`'s first attempt in a test session, its params `params` with no
/// template open and its secrets `secrets`, writing through `redaction`, its ports refusing every
/// call.
#[cfg(test)]
pub(crate) fn test_step_context(
    params: &JsonRecord,
    secrets: Vec<ResolvedStepSecret>,
    redaction: Arc<RunRedaction>,
) -> StepContext {
    use sidekicks_contracts::workflow::definition::document::{
        WorkflowDefinitionId, WorkflowNodeId,
    };

    let (params, _templates) =
        StepParams::read(params, None, "test.run").expect("the test's params read");
    let ports = crate::engine::ports::refusing_engine_ports();
    StepContext::new(StepContextParts {
        page: Arc::new(crate::engine::ports::RefusingPorts),
        file_writes: ports.file_writes,
        session_id: SessionId::new("0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7b")
            .expect("the test's session id is a UUID"),
        step: serde_json::from_value(serde_json::json!({
            "workflowRunId": "0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7c",
            "nodeId": "run", "attempt": 1, "executionIndex": 0,
        }))
        .expect("the test's step key reads"),
        workflow_version_id: WorkflowVersionId::new("0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7e")
            .expect("the test's version id"),
        node_key: WorkflowNodeKey::new(
            WorkflowDefinitionId::new("0190a2b4-7c3d-7e5f-8a1b-2c3d4e5f6a7d")
                .expect("the test's definition id is a UUID"),
            &WorkflowNodeId::new("run".to_owned()).expect("the test's node id"),
        ),
        node_name: NonEmptyText::new("Run".to_owned()).expect("the name is not empty"),
        run_index: 0,
        loop_batch: None,
        permission_level: PermissionLevel::Ask,
        working_folder: PathBuf::from("/workspace"),
        place: None,
        project: None,
        environment_rows: Arc::from([]),
        provider: Some(
            ProviderId::new("test-provider".to_owned()).expect("the test's provider id"),
        ),
        secrets,
        cancel: CancellationToken::new(),
        redaction,
        admission: None,
        step_actions: ports.step_actions,
        processes: ports.processes,
        payloads: ports.payloads,
        http: crate::engine::ports::step_http_client().expect("a step client"),
        process_captures: ports.process_captures,
        tool_calls: ports.tool_calls,
        recovering_tool: false,
        params,
        expressions: None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use secrecy::SecretString;
    use sidekicks_contracts::wire::record::JsonRecord;
    use sidekicks_ipc::redaction::CREDENTIAL_REDACTION;

    use super::test_step_context;
    use crate::secrets::redaction::RunRedaction;
    use crate::secrets::resolution::ResolvedStepSecret;

    /// A context built with a resolved secret over a redaction that does not hold it stores a log
    /// line holding the secret with the secret masked. Mutations: store the line unscrubbed; build
    /// the context without adding its secrets to the redaction.
    #[test]
    fn the_log_masks_the_steps_own_secrets() {
        let secret = ResolvedStepSecret {
            parameter: "token".to_owned(),
            value: SecretString::from("hunter2secretXYZ"),
        };
        let context = test_step_context(
            &JsonRecord::default(),
            vec![secret],
            Arc::new(RunRedaction::new(&[])),
        );
        context.write_log("token hunter2secretXYZ sent");
        assert_eq!(
            context.take_records().log_lines,
            vec![format!("token {CREDENTIAL_REDACTION} sent")]
        );
    }
}
