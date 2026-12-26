//! One `QuickJS` runtime per call. The thread owns the input items and returns a buffer or a
//! private file, so the runtime and its allocations are gone before the engine reads the output.

use std::borrow::Cow;
use std::cell::Cell;
use std::io::{BufReader, Seek as _, Write as _};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rquickjs::{Array, CatchResultExt as _, Context, Function, Runtime, Value};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::workflow::definition::item::{
    WorkflowItem, WorkflowPairedItems, WorkflowStepError,
};
use sidekicks_contracts::workflow::run::failures::{
    WorkflowStepThreadFailedDetails, WorkflowStepThreadFailedReason,
};
use sidekicks_contracts::workflow::run::step::record::WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP;
use sidekicks_platforms::wsl::WslStream;
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{checked_output, failed};
use crate::kinds::rows::value_bytes;
use crate::kinds::step_context::{
    STEP_LOG_LINE_BYTE_CAP, STEP_LOG_LINE_CAP, StepContext, step_timed_out,
};
use crate::kinds::{StepFailure, coded_step_error};
use crate::packages::QUICK_THREAD_BYTES;
use crate::secrets::redaction::RunRedaction;
use crate::wsl::{self, Request, read_bytes};

mod peak;

struct QuickStep {
    source: String,
    input: Input,
    budget: u64,
    timeout: Option<u64>,
    cancel: CancellationToken,
    delivery: Delivery,
}

enum Input {
    Items(Vec<WorkflowItem>),
    Bytes(Vec<u8>),
}

enum Delivery {
    Local(Arc<RunRedaction>),
    Guest(tokio::sync::mpsc::Sender<String>),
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
    File(NamedTempFile, usize),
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
        Ok(Self::File(file, text.len()))
    }

    fn read(self) -> Result<(Vec<WorkflowItem>, usize), StepFailure> {
        let (decoded, text_bytes) = match self {
            Self::Inline(text) => (serde_json::from_str(&text), text.len()),
            Self::File(mut file, size) => {
                let result = serde_json::from_reader(BufReader::new(file.as_file_mut()));
                file.close().map_err(failed)?;
                (result, size)
            }
        };
        let items = checked_output(decoded)?;
        let retained = if items.is_empty() {
            0
        } else {
            items.iter().map(item_bytes).sum::<usize>().max(text_bytes)
        };
        Ok((items, retained))
    }
}

// Count nested allocations on the decoder's thread. Compact JSON can represent an entire
// array of numbers in a fraction of the space needed by its decoded values.
fn item_bytes(item: &WorkflowItem) -> usize {
    let inline = size_of::<WorkflowItem>() - size_of::<serde_json::Value>();
    let mut bytes = inline + value_bytes(&item.json.0);
    if let Some(WorkflowPairedItems::Many(links)) = &item.paired_item {
        bytes += std::mem::size_of_val(links.as_slice());
    }
    if let Some(binary) = &item.binary {
        for (name, file) in binary.as_map() {
            bytes += size_of::<String>()
                + name.len()
                + std::mem::size_of_val(file)
                + file.mime_type.as_str().len()
                + file.file_name.as_str().len();
        }
    }
    if let Some(error) = &item.error {
        let message = match error {
            WorkflowStepError::Uncoded(error) => &error.message,
            WorkflowStepError::AgentResolution(error) => &error.message,
            WorkflowStepError::Coded(error) => {
                if let Some(details) = &error.details {
                    for (key, value) in details.as_map() {
                        bytes += size_of::<String>() + key.len() + value_bytes(&value.0);
                    }
                }
                &error.message
            }
        };
        bytes += message.as_str().len();
    }
    bytes
}

/// Keeps earlier results and room for the next call on the step's original reservation.
/// A running step must never wait for itself to release memory.
pub(crate) fn retain_output(context: &StepContext, size: usize, reserved: u64) {
    let Some(ticket) = &context.admission else {
        return;
    };
    if size == 0 {
        return;
    }
    let bytes = u64::try_from(size).expect("a buffer length fits in 64 bits");
    let retained = &context.quick_output_bytes;
    let total = retained.load(Ordering::Relaxed).saturating_add(bytes);
    retained.store(total, Ordering::Relaxed);
    if context.has_next_item.load(Ordering::Relaxed) {
        ticket.reserve_quick_output(total.saturating_add(reserved));
    } else if bytes > reserved {
        ticket.reserve_quick_output(total);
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
    if let Some(mut stream) = wsl::open(context, Request::Quick).await.map_err(failed)? {
        let work = run_in(context, &mut stream, source, items, budget, timeout);
        return tokio::select! {
            ()=cancel.cancelled()=>Err(failed("The step was canceled.")),
            result=work=>result,
        };
    }
    let step = QuickStep {
        source,
        input: Input::Items(items),
        budget,
        timeout,
        cancel,
        delivery: Delivery::Local(Arc::clone(&context.redaction)),
    };
    if let Some(caller) = &context.tool_call {
        caller.admit().map_err(failed)?;
    }
    let result = on_thread(step).await?;
    for line in result.log.lines {
        context.write_log(&line);
    }
    context.count_unkept_log_lines(result.log.unkept);
    if let Some(ticket) = &context.admission {
        ticket.observe_peak_bytes(result.peak).map_err(failed)?;
    }
    let output = result.output?;
    let (items, size) = tokio::task::spawn_blocking(move || output.read())
        .await
        .map_err(failed)??;
    retain_output(context, size, budget);
    Ok(items)
}

async fn on_thread(step: QuickStep) -> Result<ResultAndLog, StepFailure> {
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
    result.await.map_err(thread_failed)
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Reply {
    Line(usize),
    Done {
        peak: u64,
        unkept: usize,
        output: Result<usize, Box<WorkflowStepError>>,
    },
}

async fn run_in(
    context: &StepContext,
    stream: &mut WslStream,
    source: String,
    items: Vec<WorkflowItem>,
    budget: u64,
    timeout: Option<u64>,
) -> Result<Vec<WorkflowItem>, StepFailure> {
    let input = tokio::task::spawn_blocking(move || serde_json::to_vec(&items))
        .await
        .map_err(failed)?
        .map_err(failed)?;
    if let Some(caller) = &context.tool_call {
        caller.admit().map_err(failed)?;
    }
    stream
        .reply(&(source, budget, timeout, input.len()))
        .await
        .map_err(failed)?;
    stream.write_all(&input).await.map_err(failed)?;
    drop(input);
    loop {
        match stream.read_reply().await.map_err(failed)? {
            Reply::Line(size) => {
                let line = read_bytes(stream, size).await.map_err(failed)?;
                context.write_log(std::str::from_utf8(&line).map_err(failed)?);
            }
            Reply::Done {
                peak,
                unkept,
                output,
            } => {
                context.count_unkept_log_lines(unkept);
                if let Some(ticket) = &context.admission {
                    ticket.observe_peak_bytes(peak).map_err(failed)?;
                }
                let size = output.map_err(StepFailure::Failed)?;
                let bytes = read_bytes(stream, size).await.map_err(failed)?;
                let redaction = Arc::clone(&context.redaction);
                let (items, retained) = tokio::task::spawn_blocking(move || {
                    Output::from_json(String::from_utf8(bytes).map_err(failed)?, &redaction)?.read()
                })
                .await
                .map_err(failed)??;
                retain_output(context, retained, budget);
                return Ok(items);
            }
        }
    }
}

/// Keeps the guest interpreter isolated. Log lines leave one at a time so the daemon can
/// redact before truncating them. Unredacted output never spills into a guest file.
pub(crate) async fn serve(mut stream: WslStream) -> std::io::Result<()> {
    let (source, budget, timeout, size) = stream.read_reply().await?;
    let input = Input::Bytes(read_bytes(&mut stream, size).await?);
    let cancel = CancellationToken::new();
    let _stop = cancel.clone().drop_guard();
    let (send, mut receive) = tokio::sync::mpsc::channel(1);
    let run = on_thread(QuickStep {
        source,
        input,
        budget,
        timeout,
        cancel,
        delivery: Delivery::Guest(send),
    });
    let (mut reader, mut writer) = stream.split();
    let done = tokio::select! {
        _=reader.read_u8()=>return Err(std::io::ErrorKind::Interrupted.into()),
        done=async{
            tokio::pin!(run);
            let mut result=None;
            loop{
                tokio::select!{
                    step=&mut run,if result.is_none()=>result=Some(step),
                    line=receive.recv()=>match line{
                        Some(line)=>{
                            writer.reply(&Reply::Line(line.len())).await?;
                            writer.write_all(line.as_bytes()).await?;
                        }
                        None=>break,
                    }
                }
            }
            Ok::<_,std::io::Error>(match result{Some(step)=>step,None=>run.await})
        }=>done?,
    };
    let (peak, unkept, output) = match done {
        Ok(result) => (result.peak, result.log.unkept, result.output),
        Err(error) => (0, 0, Err(error)),
    };
    let (size, bytes) = match output {
        Ok(Output::Inline(text)) => (Ok(text.len()), text.into_bytes()),
        Err(StepFailure::Failed(error)) => (Err(error), Vec::new()),
        _ => unreachable!("a guest interpreter returns in-memory JSON or a step error"),
    };
    writer
        .reply(&Reply::Done {
            peak,
            unkept,
            output: size,
        })
        .await?;
    writer.write_all(&bytes).await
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
        let input = match self.input {
            Input::Items(items) => serde_json::to_vec(&items).map_err(failed)?,
            Input::Bytes(bytes) => bytes,
        };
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
                match &self.delivery {
                    Delivery::Local(redaction) => {
                        let line = redaction.scrub(&line);
                        log.lines.push(
                            line[..line.floor_char_boundary(STEP_LOG_LINE_BYTE_CAP)].to_owned(),
                        );
                    }
                    Delivery::Guest(send) => {
                        if send.blocking_send(line).is_err() {
                            break;
                        }
                    }
                }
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
        match self.delivery {
            Delivery::Local(redaction) => Output::from_json(output, &redaction),
            Delivery::Guest(_) => Ok(Output::Inline(output)),
        }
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
