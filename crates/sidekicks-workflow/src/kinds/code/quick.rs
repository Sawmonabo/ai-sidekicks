//! One `QuickJS` runtime per step. The thread owns the input items and returns a buffer or a
//! private file, so the runtime and its allocations are gone before the engine reads the output.

use std::borrow::Cow;
use std::cell::Cell;
use std::io::{BufReader, Seek as _, Write as _};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rquickjs::{Array, CatchResultExt as _, Context, Function, Runtime, Value};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::failures::{
    WorkflowStepThreadFailedDetails, WorkflowStepThreadFailedReason,
};
use sidekicks_contracts::workflow::run::step::record::WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP;
use tempfile::NamedTempFile;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{checked_output, failed};
use crate::kinds::step_context::{
    STEP_LOG_LINE_BYTE_CAP, STEP_LOG_LINE_CAP, StepContext, step_timed_out,
};
use crate::kinds::{StepFailure, coded_step_error};
use crate::packages::QUICK_THREAD_BYTES;
use crate::secrets::redaction::RunRedaction;

mod peak;

struct QuickStep {
    source: String,
    items: Vec<WorkflowItem>,
    budget: u64,
    timeout: Option<u64>,
    cancel: CancellationToken,
    redaction: Arc<RunRedaction>,
}

struct ResultAndLog {
    output: Result<Output, StepFailure>,
    log: StepLog,
    peak: u64,
}

#[derive(Default)]
struct StepLog {
    lines: Vec<String>,
    unkept: usize,
}

enum Output {
    Inline(String),
    File(NamedTempFile),
}

impl Output {
    fn from_json(text: String, redaction: &RunRedaction) -> Result<Self, StepFailure> {
        if text.len() <= WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP {
            return Ok(Self::Inline(text));
        }
        let mut file = NamedTempFile::new().map_err(failed)?;
        if matches!(redaction.scrub(&text), Cow::Owned(_)) {
            // A needle might be a number. Mask it as a JSON string to keep the file readable.
            let mut value = serde_json::from_str(&text).map_err(failed)?;
            redaction.scrub_json(&mut value);
            serde_json::to_writer(&mut file, &value).map_err(failed)?;
        } else {
            file.write_all(text.as_bytes()).map_err(failed)?;
        }
        file.rewind().map_err(failed)?;
        Ok(Self::File(file))
    }

    fn read(self) -> Result<Vec<WorkflowItem>, StepFailure> {
        let decoded = match self {
            Self::Inline(text) => serde_json::from_str(&text),
            Self::File(mut file) => {
                let result = serde_json::from_reader(BufReader::new(file.as_file_mut()));
                file.close().map_err(failed)?;
                result
            }
        };
        checked_output(decoded)
    }
}

/// Runs a quick step. Fails on a thread, runtime, program, timeout, budget or output error.
pub(super) async fn run(
    context: &StepContext,
    source: String,
    items: Vec<WorkflowItem>,
    budget: u64,
    timeout: Option<u64>,
) -> Result<Vec<WorkflowItem>, StepFailure> {
    let cancel = context.cancel.child_token();
    let _stop_on_drop = cancel.clone().drop_guard();
    let step = QuickStep {
        source,
        items,
        budget,
        timeout,
        cancel,
        redaction: Arc::clone(&context.redaction),
    };
    let (done, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("workflow-code".to_owned())
        .stack_size(usize::try_from(QUICK_THREAD_BYTES).expect("the thread's stack fits"))
        .spawn(move || {
            let result = step.run();
            sidekicks_platforms::collect_freed_memory();
            // The receiver goes away if the daemon stops during the step.
            drop(done.send(result));
        })
        .map_err(thread_failed)?;
    let result = result.await.map_err(thread_failed)?;
    for line in result.log.lines {
        context.write_log(&line);
    }
    context.count_unkept_log_lines(result.log.unkept);
    if let Some(ticket) = &context.admission {
        ticket
            .observe_interpreter_peak(result.peak)
            .map_err(failed)?;
    }
    let output = result.output?;
    tokio::task::spawn_blocking(move || output.read())
        .await
        .map_err(failed)?
}

impl QuickStep {
    fn run(self) -> ResultAndLog {
        let peak = Rc::new(Cell::new(0));
        let mut log = StepLog::default();
        let output = self.evaluate(&peak, &mut log);
        ResultAndLog {
            output,
            log,
            peak: peak.get() as u64,
        }
    }

    fn evaluate(self, peak: &Rc<Cell<usize>>, log: &mut StepLog) -> Result<Output, StepFailure> {
        let start = Instant::now();
        let runtime =
            Runtime::new_with_alloc(peak::Measured::new(Rc::clone(peak))).map_err(thread_failed)?;
        runtime.set_memory_limit(usize::try_from(self.budget).map_err(failed)?);
        let limit = self.timeout.map(Duration::from_millis);
        let cancel = self.cancel.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            cancel.is_cancelled() || limit.is_some_and(|span| start.elapsed() >= span)
        })));
        let context = Context::full(&runtime).map_err(thread_failed)?;
        let input = serde_json::to_vec(&self.items).map_err(failed)?;
        drop(self.items);
        let result = context.with(|ctx| {
            let logs = Array::new(ctx.clone())?;
            let execution = (|| {
                // The logger lives entirely in this context. There are no native functions for
                // the program to call, and the program never receives a reference to the log.
                let install: Function = ctx.eval(
                    r"(lines, limit) => {
                    Object.setPrototypeOf(lines, null);
                    let count = 0;
                    const record = (...args) => {
                        if (count < limit) {
                            lines[count++] = args.map(v =>
                                typeof v === 'string' ? v : JSON.stringify(v)).join(' ');
                        } else {
                            lines[limit] = ++count - limit;
                        }
                    };
                    globalThis.console = {log:record, info:record, warn:record, error:record};
                }",
                )?;
                install.call::<_, ()>((logs.clone(), STEP_LOG_LINE_CAP))?;
                let items = ctx.json_parse(input)?;
                let function: Function =
                    ctx.eval(format!("(function(items) {{\n{}\n}})", self.source))?;
                let result: Value = function.call((items,))?;
                ctx.json_stringify(result)?
                    .map(|output| output.to_string())
                    .transpose()
            })()
            .catch(&ctx)
            .map_err(|error| match &error {
                rquickjs::CaughtError::Error(rquickjs::Error::Allocation) => over_budget(),
                rquickjs::CaughtError::Exception(exception)
                    if exception.message().as_deref() == Some("out of memory") =>
                {
                    over_budget()
                }
                rquickjs::CaughtError::Error(_)
                | rquickjs::CaughtError::Exception(_)
                | rquickjs::CaughtError::Value(_) => failed(error),
            });
            for line in logs.iter::<String>().take(STEP_LOG_LINE_CAP) {
                let line = line?;
                let line = self.redaction.scrub(&line);
                log.lines
                    .push(line[..line.floor_char_boundary(STEP_LOG_LINE_BYTE_CAP)].to_owned());
            }
            if logs.len() > STEP_LOG_LINE_CAP {
                log.unkept = logs.get(STEP_LOG_LINE_CAP)?;
            }
            Ok::<_, rquickjs::Error>(execution)
        });
        drop(context);
        drop(runtime);
        if let Some(limit_ms) = self.timeout
            && start.elapsed() >= Duration::from_millis(limit_ms)
        {
            return Err(step_timed_out(limit_ms));
        }
        let output = result
            .map_err(failed)??
            .ok_or_else(|| failed("Return a JSON array of items."))?;
        Output::from_json(output, &self.redaction)
    }
}

fn thread_failed(error: impl std::fmt::Display) -> StepFailure {
    let details = WorkflowStepThreadFailedDetails {
        reason: WorkflowStepThreadFailedReason::StartFailed,
    };
    StepFailure::Failed(Box::new(coded_step_error(
        RefusalCode::WorkflowStepThreadFailed,
        format!("The JavaScript engine could not start. {error}"),
        json!(details),
        None,
    )))
}

fn over_budget() -> StepFailure {
    StepFailure::Failed(Box::new(coded_step_error(
        RefusalCode::WorkflowCodeOverBudget,
        "The code used more memory than its budget allows.".to_owned(),
        json!({}),
        None,
    )))
}
