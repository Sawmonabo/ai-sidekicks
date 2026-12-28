//! The content partition of an append: machine-authored prose kept whole in
//! `session_events.content_payload` beside the event, with the description members it adds to
//! `payload` (its length, and its encoding once it is stored compressed), and the check that
//! refuses a payload seeding those members. A tool completion whose
//! body holds patches stores each file in parts, so a range of one file reads only those parts.
//! The completion itself stores the printed text or, for a patch alone, the file list's opening.
//! The log service writes the rows; this module touches no database.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::{
    CONTENT_ENCODING_PAYLOAD_KEY, CONTENT_LENGTH_PAYLOAD_KEY,
};
use sidekicks_contracts::event::registry::SessionEventType;

use crate::events::content::codec::StoredBody;
use crate::transcript::whole_patch::{
    OMITTED_PATCHES_PAYLOAD_KEY, PATCH_FILES_OPENING, PATCH_OUTPUT_PAYLOAD_KEY, PatchFilePart,
    WholePatchFile, has_patch_files, patch_file_parts,
};

/// The `payload` members only this module may set; `contentType` is the producer's.
const CONTENT_DESCRIPTION_PAYLOAD_KEYS: [&str; 3] = [
    CONTENT_LENGTH_PAYLOAD_KEY,
    CONTENT_ENCODING_PAYLOAD_KEY,
    PATCH_OUTPUT_PAYLOAD_KEY,
];

/// A producer pre-seeded a content description member; it names the key only.
#[derive(Debug, thiserror::Error)]
#[error(
    "{refuser} refuses an event whose payload already carries {seeded_key}: the append path \
     sets that member from the body it actually stores. Pass the prose as the content body."
)]
pub struct ContentDescriptionSeededError {
    /// Who refused, as the append path names itself.
    pub(crate) refuser: &'static str,
    /// The member the payload already carried.
    pub(crate) seeded_key: &'static str,
}

/// A content partition on an event type whose registered payload declares no content members,
/// which would be stored carrying members its own schema rejects.
#[derive(Debug, thiserror::Error)]
#[error(
    "refuses a content partition on event type {event_type}: machine-authored prose is kept only \
     for {}, the types whose registered payload declares the content members",
    body_bearing_type_names()
)]
pub struct ContentPartitionRefusedError {
    /// The envelope's type.
    pub(crate) event_type: String,
}

/// A patch-bearing completion whose body is not a list of the files its payload names, which only
/// a producer's mistake can send.
#[derive(Debug, thiserror::Error)]
pub enum PatchFilesRefusedError {
    /// The body does not read as `{"files": [...]}`.
    #[error("a tool completion naming patches carries a body that is not its file list")]
    Body(#[source] serde_json::Error),
    /// The body holds another count of files than the payload names.
    #[error("a tool completion names {named} patched files and its body holds {held}")]
    FileCount {
        /// How many files `omittedPatches` names.
        named: usize,
        /// How many the body holds.
        held: usize,
    },
    /// A file of the body reads as no file's shape.
    #[error("file {file_index} of a tool completion's file list is not a file's patch")]
    File {
        /// The file's place in the list.
        file_index: usize,
        /// Why it does not read.
        #[source]
        cause: serde_json::Error,
    },
}

/// Where one stored part of a patch-bearing completion sits in its file list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PatchPartPlace {
    /// The file it stores part of, by its place in the list.
    pub(crate) file_index: usize,
    /// On a part of the file's text, the UTF-8 offset in the text of its first byte.
    pub(crate) text_offset: Option<usize>,
}

/// One stored part of a patch-bearing completion: its payload, its place and its body.
pub(crate) struct PatchPartRow {
    /// The completion's payload without the files it names, describing this part's body alone.
    pub(crate) payload: Map<String, Value>,
    /// Where it sits.
    pub(crate) place: PatchPartPlace,
    /// Its stored body.
    pub(crate) body: StoredBody,
}

/// A patch-bearing completion's body as its rows store it.
pub(crate) struct PatchFileRows {
    /// The printed output or the opening of a patch-only file list.
    pub(crate) opening: StoredBody,
    /// Every part of every file, in the body's order.
    pub(crate) parts: Vec<PatchPartRow>,
}

/// The body of a patch-bearing completion as read for its cut.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchFilesBody<'body> {
    #[serde(borrow)]
    files: Vec<&'body RawValue>,
    #[serde(default)]
    output: String,
}

/// A copied event is a fresh append. Its new body determines these description members.
pub fn remove_content_description(payload: &mut Map<String, Value>) {
    for key in CONTENT_DESCRIPTION_PAYLOAD_KEYS {
        payload.remove(key);
    }
}

/// Refuses a payload that pre-seeds a content description member, so a false length or encoding
/// cannot be stored on either append path.
pub(crate) fn assert_no_seeded_content_description(
    payload: &Map<String, Value>,
    refuser: &'static str,
) -> Result<(), ContentDescriptionSeededError> {
    match CONTENT_DESCRIPTION_PAYLOAD_KEYS
        .into_iter()
        .find(|key| payload.contains_key(*key))
    {
        Some(seeded_key) => Err(ContentDescriptionSeededError {
            refuser,
            seeded_key,
        }),
        None => Ok(()),
    }
}

fn body_bearing_type_names() -> String {
    SessionEventType::ALL
        .iter()
        .filter(|event_type| event_type.carries_content())
        .map(|event_type| event_type.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Adds to `payload` the description of `body`, an event of `event_type`'s machine-authored prose,
/// and returns the body `content_payload` stores whole, however long; a patch-bearing completion is
/// stored by [`compose_patch_file_rows`] instead. Fails on a type that declares no content members.
pub(crate) fn compose_content_payload(
    event_type: SessionEventType,
    payload: &mut Map<String, Value>,
    body: String,
) -> Result<StoredBody, ContentPartitionRefusedError> {
    if !event_type.carries_content() {
        return Err(ContentPartitionRefusedError {
            event_type: event_type.as_str().to_owned(),
        });
    }
    Ok(describe_stored_body(payload, StoredBody::new(body)))
}

/// Writes into `payload` the length of `body` and, when it is stored compressed, its encoding, and
/// hands the body back.
fn describe_stored_body(payload: &mut Map<String, Value>, body: StoredBody) -> StoredBody {
    payload.insert(
        CONTENT_LENGTH_PAYLOAD_KEY.to_owned(),
        Value::from(body.len()),
    );
    if let Some(encoding) = body.encoding() {
        payload.insert(
            CONTENT_ENCODING_PAYLOAD_KEY.to_owned(),
            serde_json::to_value(encoding).expect("an encoding writes as its word"),
        );
    }
    body
}

/// Whether an event of `event_type` with `payload` is a tool completion naming one or more files
/// its body's patches cover, whose body is stored in parts of each file; an empty list names none.
pub(crate) fn is_patch_bearing(event_type: SessionEventType, payload: &Map<String, Value>) -> bool {
    event_type == SessionEventType::AgentToolCallCompleted && has_patch_files(payload)
}

/// A file's place or a text offset of a `PatchPartPlace` as its column stores it; panics only on
/// a value past `i64`, which no stored file list or text reaches.
pub fn stored_index(index: usize) -> i64 {
    i64::try_from(index).expect("a file's place or a text offset lies far below 2^63")
}

fn read_patch_body<'body>(
    payload: &Map<String, Value>,
    body: &'body str,
) -> Result<PatchFilesBody<'body>, PatchFilesRefusedError> {
    let decoded: PatchFilesBody<'_> =
        serde_json::from_str(body).map_err(PatchFilesRefusedError::Body)?;
    let named = payload
        .get(OMITTED_PATCHES_PAYLOAD_KEY)
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if named != decoded.files.len() {
        return Err(PatchFilesRefusedError::FileCount {
            named,
            held: decoded.files.len(),
        });
    }
    Ok(decoded)
}

fn printed_output(payload: &mut Map<String, Value>, output: String) -> Option<String> {
    if output.is_empty() {
        return None;
    }
    payload.insert(PATCH_OUTPUT_PAYLOAD_KEY.to_owned(), Value::Bool(true));
    Some(output)
}

/// Read a mapped completion's printed output without preparing stored parts.
pub(crate) fn read_patch_output(
    payload: &mut Map<String, Value>,
    body: &str,
) -> Result<Option<String>, PatchFilesRefusedError> {
    let decoded = read_patch_body(payload, body)?;
    Ok(printed_output(payload, decoded.output))
}

impl PatchFilesBody<'_> {
    fn visit_parts(
        &self,
        mut visit: impl FnMut(usize, PatchFilePart),
    ) -> Result<(), PatchFilesRefusedError> {
        for (file_index, file) in self.files.iter().enumerate() {
            let file = serde_json::from_str::<WholePatchFile>(file.get())
                .map_err(|cause| PatchFilesRefusedError::File { file_index, cause })?;
            for part in patch_file_parts(&file, file_index, self.files.len()) {
                visit(file_index, part);
            }
        }
        Ok(())
    }
}

/// Rows a detached event and body will occupy on append, or none for an invalid
/// content partition. Count the same file parts the writer will actually store.
pub fn append_width(
    event_type: SessionEventType,
    payload: &Map<String, Value>,
    body: Option<&str>,
) -> Option<usize> {
    assert_no_seeded_content_description(payload, "history").ok()?;
    let mut width = 1;
    if let Some(body) = body {
        if !event_type.carries_content() {
            return None;
        }
        if is_patch_bearing(event_type, payload) {
            read_patch_body(payload, body)
                .ok()?
                .visit_parts(|_, _| width += 1)
                .ok()?;
        }
    }
    Some(width)
}

/// Cuts a completion into its own body and its bounded indexed file parts. Refuses a malformed
/// list or file, or a different file count from the payload.
pub(crate) fn compose_patch_file_rows(
    payload: &mut Map<String, Value>,
    body: &str,
) -> Result<PatchFileRows, PatchFilesRefusedError> {
    let decoded = read_patch_body(payload, body)?;
    let mut part_payload = payload.clone();
    part_payload.remove(OMITTED_PATCHES_PAYLOAD_KEY);
    let mut parts = Vec::new();
    decoded.visit_parts(|file_index, part| {
        let mut payload = part_payload.clone();
        let body = describe_stored_body(&mut payload, StoredBody::new(part.body));
        parts.push(PatchPartRow {
            payload,
            place: PatchPartPlace {
                file_index,
                text_offset: part.text_offset,
            },
            body,
        });
    })?;
    let body =
        printed_output(payload, decoded.output).unwrap_or_else(|| PATCH_FILES_OPENING.to_owned());
    let opening = describe_stored_body(payload, StoredBody::new(body));
    Ok(PatchFileRows { opening, parts })
}
