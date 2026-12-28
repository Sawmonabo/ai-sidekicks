//! One JSON-RPC message as the relay reads it, from a client or from the executor: the members it
//! routes by, read once per line and borrowed from it, each side's params read only for the members
//! that side's routing uses, and the splice that puts the relay's ids in place of a line's own
//! without parsing or re-serializing the rest.

use std::borrow::Cow;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;

use crate::exec_relay::executor_end::OutputStream;
use crate::exec_relay::methods::RelayIdKind;

/// The members of a message the relay routes by, its params read as `Params`; the rest passes on
/// as it came.
#[derive(Deserialize)]
pub(super) struct RoutedMessage<'line, Params> {
    /// The request's or the answer's id, as raw JSON.
    #[serde(borrow, default)]
    pub(super) id: Option<&'line RawValue>,
    /// The request's or the notification's method.
    #[serde(borrow, default)]
    pub(super) method: Option<Cow<'line, str>>,
    /// The members of its params the reading side uses; `None` where the message has none.
    pub(super) params: Option<Params>,
    /// An answer's result, as raw JSON.
    #[serde(borrow, default)]
    pub(super) result: Option<&'line RawValue>,
    /// An answer's refusal, as raw JSON.
    #[serde(borrow, default)]
    pub(super) error: Option<&'line RawValue>,
}

/// A message read for its id, method, result and refusal alone, where its params do not read as
/// the reading side's members.
pub(super) type MessageHead<'line> = RoutedMessage<'line, IgnoredAny>;

/// The members of a client request's params, or of the executor's result answering one, the relay
/// reads: the ids it maps, an `initialize`'s resumed session, a missing-path watch's paths and an
/// http request's streaming. Each is kept raw and read only by the method that uses it, so a member
/// another method gives another shape never refuses the request.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct ClientParams<'line> {
    /// The process the message names, as raw JSON.
    #[serde(borrow)]
    pub(super) process_id: Option<&'line RawValue>,
    /// The open file the message names by its handle, as raw JSON.
    #[serde(borrow)]
    pub(super) handle_id: Option<&'line RawValue>,
    /// The path a file operation names.
    #[serde(borrow)]
    pub(super) path: Option<&'line RawValue>,
    /// The paths a batch of file metadata reads names.
    #[serde(borrow)]
    pub(super) paths: Option<&'line RawValue>,
    /// The source of a file copy.
    #[serde(borrow)]
    pub(super) source_path: Option<&'line RawValue>,
    /// The destination of a file copy.
    #[serde(borrow)]
    pub(super) destination_path: Option<&'line RawValue>,
    /// Whether a copy or removal includes directory contents.
    #[serde(borrow)]
    pub(super) recursive: Option<&'line RawValue>,
    /// Whether a file operation follows symbolic links.
    #[serde(borrow)]
    pub(super) follow_symlinks: Option<&'line RawValue>,
    /// Whether an open replaces the file or reads it.
    #[serde(borrow)]
    pub(super) mode: Option<&'line RawValue>,
    /// Whole-file bytes of a write.
    #[serde(borrow)]
    pub(super) data_base64: Option<&'line RawValue>,
    /// Bytes and position of a block in a replacement handle.
    #[serde(borrow)]
    pub(super) chunk: Option<&'line RawValue>,
    #[serde(borrow)]
    pub(super) offset: Option<&'line RawValue>,
    /// The http request the message names, as raw JSON.
    #[serde(borrow)]
    pub(super) request_id: Option<&'line RawValue>,
    /// A missing-path watch's own id, a number, as raw JSON.
    #[serde(borrow)]
    pub(super) watch_id: Option<&'line RawValue>,
    /// The paths a missing-path watch waits to see appear, as raw JSON.
    #[serde(borrow)]
    pub(super) missing: Option<&'line RawValue>,
    /// The one path a missing-path watch waits to stay, as raw JSON.
    #[serde(borrow)]
    pub(super) present: Option<&'line RawValue>,
    /// Whether an http request streams its body as deltas after its answer, as raw JSON.
    #[serde(borrow)]
    pub(super) stream_response: Option<&'line RawValue>,
    /// The session an `initialize` resumes, that of a connection that dropped, as raw JSON.
    #[serde(borrow)]
    pub(super) resume_session_id: Option<&'line RawValue>,
}

/// The members of the params of an executor's ask or notification the relay routes by.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct ExecutorParams<'line> {
    /// The process the message names, as raw JSON.
    #[serde(borrow)]
    pub(super) process_id: Option<&'line RawValue>,
    /// The http request the message names, as raw JSON.
    #[serde(borrow)]
    pub(super) request_id: Option<&'line RawValue>,
    /// The number of a process's event, which orders its events.
    pub(super) seq: Option<u64>,
    /// The exit code a `process/exited` reports.
    pub(super) exit_code: Option<i32>,
    /// The stream a `process/output` chunk came on.
    pub(super) stream: Option<OutputStream>,
    /// The executor's missing-path watch that fired, a number.
    pub(super) watch_id: Option<u64>,
    /// Whether a body delta is its request's last.
    pub(super) done: bool,
    /// A body delta's failure, which also makes it its request's last, as raw JSON.
    #[serde(borrow)]
    pub(super) error: Option<&'line RawValue>,
}

/// An answer's refusal, as far as the relay reads it.
#[derive(Deserialize)]
struct RefusedRequest {
    /// The executor's machine-readable refusal.
    code: Option<i64>,
    /// The refusal in words.
    message: Option<String>,
}

impl<'line, Params: Deserialize<'line>> RoutedMessage<'line, Params> {
    /// `line` read as one message; `None` for a line that is no JSON object or whose members do
    /// not read.
    pub(super) fn read(line: &'line str) -> Option<Self> {
        // A struct also reads from a JSON array, which no message is.
        if !line.trim_start().starts_with('{') {
            return None;
        }
        serde_json::from_str(line).ok()
    }
}

impl<'line, Params> RoutedMessage<'line, Params> {
    /// The message with no params read, for a side that routes it by its other members alone.
    pub(super) fn without_params<OtherParams>(self) -> RoutedMessage<'line, OtherParams> {
        RoutedMessage {
            id: self.id,
            method: self.method,
            params: None,
            result: self.result,
            error: self.error,
        }
    }

    /// The native executor maps only `NotFound` to this RPC error.
    pub(super) fn file_not_found(&self) -> bool {
        self.result.is_none()
            && self
                .error
                .and_then(|error| serde_json::from_str::<RefusedRequest>(error.get()).ok())
                .is_some_and(|error| error.code == Some(-32004))
    }

    /// The words of an answer's refusal; `None` where it gave none.
    pub(super) fn refusal_words(&self) -> Option<String> {
        let refusal: RefusedRequest = serde_json::from_str(self.error?.get()).ok()?;
        refusal.message
    }
}

impl<'line> ClientParams<'line> {
    /// The member that names an id of `kind`, as raw JSON.
    pub(super) fn id_of(&self, kind: RelayIdKind) -> Option<&'line RawValue> {
        match kind {
            RelayIdKind::Process => self.process_id,
            RelayIdKind::FileHandle => self.handle_id,
            RelayIdKind::HttpRequest => self.request_id,
        }
    }
}

/// The text of `field`, a raw JSON value; `None` for one that is no string.
pub(super) fn text_of(field: &RawValue) -> Option<String> {
    serde_json::from_str(field.get()).ok()
}

/// `line` with each field's replacement, raw JSON, in its place, every field a slice of `line` its
/// parse borrowed, so the rest of the line is copied once and never parsed again.
pub(super) fn splice<'field>(
    line: &str,
    fields: impl IntoIterator<Item = (&'field RawValue, &'field str)>,
) -> String {
    let mut spans: Vec<(usize, usize, &str)> = fields
        .into_iter()
        .map(|(field, replacement)| {
            let start = field.get().as_ptr().addr() - line.as_ptr().addr();
            (start, start + field.get().len(), replacement)
        })
        .collect();
    spans.sort_unstable_by_key(|(start, _end, _replacement)| *start);
    let mut spliced = String::with_capacity(line.len());
    let mut copied = 0;
    for (start, end, replacement) in spans {
        spliced.push_str(&line[copied..start]);
        spliced.push_str(replacement);
        copied = end;
    }
    spliced.push_str(&line[copied..]);
    spliced
}
