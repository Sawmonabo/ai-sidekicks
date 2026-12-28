//! Rename entry references, never provider tool or response IDs or literal arguments.
//! The field selection follows claude-agent-sdk-rust 3.0.0, see the crate's MIT notice.

use serde_json::{Value, json, value::RawValue};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write};

use super::super::chain::ActiveChain;
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;

type Names = HashMap<String, String>;

fn rename(value: &mut Value, names: &Names) {
    match value {
        Value::String(name) => {
            if let Some(new_name) = names.get(name) {
                name.clone_from(new_name);
            }
        }
        Value::Array(values) => {
            for item in values {
                if let Value::String(name) = item
                    && let Some(new) = names.get(name)
                {
                    name.clone_from(new);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => {}
    }
}

fn references(entry: &mut Value, names: &Names) {
    for path in [
        "/mergedSendUuids",
        "/attachment/source_uuid",
        "/fold/command/source_uuid",
        "/spokenOnCall/lineUuids",
        "/sourceToolAssistantUUID",
        "/attachment/answersRow",
        "/attachment/rowUuid",
        "/attachment/promptUuid",
        "/attachment/prompts",
        "/attachment/rest",
        "/compactMetadata/preservedSegment/anchorUuid",
        "/compactMetadata/preservedSegment/headUuid",
        "/compactMetadata/preservedSegment/tailUuid",
        "/compactMetadata/preservedMessages/anchorUuid",
        "/compactMetadata/preservedMessages/uuids",
        "/compactMetadata/preservedMessages/allUuids",
    ] {
        if let Some(value) = entry.pointer_mut(path) {
            rename(value, names);
        }
    }
    if let Some(meta) = entry
        .get_mut("compactMetadata")
        .and_then(Value::as_object_mut)
    {
        meta.remove("runningTurnSends");
    }
    if let Some(values) = entry
        .pointer_mut("/attachment/nameOnlyAnnouncements")
        .and_then(Value::as_array_mut)
    {
        values.retain_mut(|value| {
            let Some(id) = value.as_str().and_then(|id| names.get(id)) else {
                return false;
            };
            *value = json!(id);
            true
        });
    }
    if let Some(id) = entry.get_mut("logicalParentUuid") {
        *id = json!(id.as_str().and_then(|key| names.get(key)));
    }
}

// Retain the original bytes of the message. Re-serializing tool arguments as
// JSON numbers can change a value that is wider than the reader's integers.
fn encode(
    bytes: &[u8],
    name: &str,
    parent: Option<&String>,
    source: &str,
    native: &str,
    names: &Names,
) -> io::Result<Vec<u8>> {
    let mut object: serde_json::Map<String, Value> = serde_json::from_slice(bytes)?;
    let message = if object.remove("message").is_some() {
        #[derive(serde::Deserialize)]
        struct Body<'a> {
            #[serde(borrow)]
            message: &'a RawValue,
        }
        Some(serde_json::from_slice::<Body<'_>>(bytes)?.message)
    } else {
        None
    };
    if object.get("sessionId").is_some_and(|id| id != source)
        || object.get("uuid").and_then(Value::as_str) != Some(name)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for key in [
        "sessionKind",
        "entrypointInherited",
        "nestedSession",
        "teamName",
        "agentName",
        "slug",
        "summarizedTurnPromptUuids",
        "droppedPromptUuids",
        "sentAsUuid",
        "turnAttributionKey",
        "askedToGoOn",
    ] {
        object.remove(key);
    }
    let mut entry = Value::Object(object);
    references(&mut entry, names);
    if entry["subtype"] == "model_refusal_fallback" {
        entry["neutralizedByFork"] = json!(true);
    }
    entry["isSidechain"] = json!(false);
    entry["forkedFrom"] = json!({"sessionId":source,"messageUuid":name});
    entry["sessionId"] = json!(native);
    entry["uuid"] = json!(names[name]);
    entry["parentUuid"] = json!(parent);
    let mut out = serde_json::to_vec(&entry)?;
    if let Some(message) = message {
        out.pop();
        out.extend_from_slice(b",\"message\":");
        out.extend_from_slice(message.get().as_bytes());
        out.push(b'}');
    }
    if out.len() > CLAUDE_OUTPUT_LINE_MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    out.push(b'\n');
    Ok(out)
}

pub(super) fn write(
    mut input: &File,
    mut output: impl Write,
    chain: &ActiveChain,
    source: &str,
    native: &str,
    title: &str,
) -> io::Result<()> {
    let names: Names = chain
        .rows
        .iter()
        .filter(|row| !row.progress)
        .map(|row| (row.id.clone(), mint_uuid_v7().to_string()))
        .collect();
    let mut parent = None;
    let mut bytes = Vec::new();
    for row in chain.rows.iter().filter(|row| !row.progress) {
        bytes.resize(row.length, 0);
        input.seek(SeekFrom::Start(row.offset))?;
        input.read_exact(&mut bytes)?;
        if blake3::hash(&bytes) != row.digest {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let next = encode(&bytes, &row.id, parent, source, native, &names)?;
        output.write_all(&next)?;
        parent = names.get(&row.id);
    }
    if parent.is_none() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let line = json!({"type":"custom-title","uuid":mint_uuid_v7().to_string(),"sessionId":native,"customTitle":title,"timestamp":jiff::Timestamp::now().to_string()});
    let end = format!("{line}\n");
    output.write_all(end.as_bytes())
}
