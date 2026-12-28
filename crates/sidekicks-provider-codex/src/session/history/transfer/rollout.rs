//! Make one self-contained rollout per thread. A physical fork or revert can keep
//! an exact prefix of a different file. Its retained byte and ordinal boundaries
//! must agree before any of the new history can be used.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Seek as _, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest as _, Sha256};
use sidekicks_provider::driver::import::transfer::{
    MAX_NATIVE_BYTES, NativeCapture, NativeFile, NativeHistory, NativeStage, PreparedHistory,
    visit_records,
};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use uuid::Uuid;

use super::references::References;
use super::{Thread, invalid};
use crate::auth_status::AccountScope;
use crate::telemetry::rollouts::fallback::rollout_ids;

const MAX_LINE: usize = 64 * 1024 * 1024;
const MAX_SEGMENTS: usize = 128;

#[derive(Deserialize, Serialize)]
struct Line {
    timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ordinal: Option<u64>,
    #[serde(rename = "type")]
    kind: String,
    payload: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Box<RawValue>>,
}

#[derive(Clone, Copy, Deserialize)]
struct Cut {
    thread_id: Uuid,
    end_ordinal_exclusive: u64,
    end_byte_offset: u64,
}

struct Segment {
    input: NativeFile,
    compressed: bool,
    end: Option<Cut>,
    start: Option<u64>,
}

impl Segment {
    fn reader(&self) -> io::Result<Box<dyn Read + '_>> {
        let mut file = self.input.reader();
        file.rewind()?;
        let reader: Box<dyn Read + '_> = if self.compressed {
            let mut decoder = zstd::stream::read::Decoder::new(file)?;
            decoder.window_log_max(26)?;
            Box::new(decoder)
        } else {
            Box::new(file)
        };
        Ok(reader)
    }

    fn visit(&self, mut visit: impl FnMut(Line) -> io::Result<bool>) -> io::Result<()> {
        let mut next = self.start;
        let mut first = true;
        let mut stopped = false;
        visit_records(self.reader()?, MAX_LINE, |bytes, offset| {
            let line: Line = serde_json::from_slice(bytes)?;
            if line.ordinal != next
                || first != (line.kind == "session_meta")
                || line.timestamp.is_empty()
            {
                return Err(invalid());
            }
            first = false;
            if let Some(ordinal) = &mut next {
                *ordinal = ordinal.checked_add(1).ok_or_else(invalid)?;
            }
            if let Some(cut) = self.end {
                let ordinal = next.ok_or_else(invalid)?;
                if ordinal > cut.end_ordinal_exclusive
                    || offset > cut.end_byte_offset
                    || (ordinal == cut.end_ordinal_exclusive) != (offset == cut.end_byte_offset)
                {
                    return Err(invalid());
                }
                stopped = ordinal == cut.end_ordinal_exclusive;
            }
            if !visit(line)? {
                stopped = true;
            }
            Ok(!stopped)
        })?;
        if first || !stopped && self.end.is_some() {
            return Err(invalid());
        }
        self.input.verify()
    }

    fn header(&self) -> io::Result<Line> {
        let mut header = None;
        visit_records(self.reader()?, MAX_LINE, |bytes, _| {
            let line: Line = serde_json::from_slice(bytes)?;
            if line.kind != "session_meta" {
                return Err(invalid());
            }
            header = Some(line);
            Ok(false)
        })?;
        self.input.verify()?;
        header.ok_or_else(invalid)
    }
}

pub(super) fn capture(
    home: &Path,
    root: &NativeStage,
    files: &[(Thread, PathBuf)],
    scope: &AccountScope,
) -> io::Result<()> {
    let mut catalog = None;
    let mut capture = NativeCapture::new(home);
    for (index, (thread, path)) in files.iter().enumerate() {
        let mut segments = Vec::new();
        let mut seen = HashSet::new();
        let mut end: Option<Cut> = None;
        let mut current = path.clone();
        let mut restricted = false;
        let mut primary = None;
        loop {
            root.check_cancel()?;
            let (owner, rollout, compressed) = identity(home, &current)?;
            if end.map_or(thread.id != owner, |cut| cut.thread_id != rollout)
                || !seen.insert(rollout)
                || segments.len() >= MAX_SEGMENTS
            {
                return Err(invalid());
            }
            let input = capture.open(&current)?;
            let mut segment = Segment {
                input,
                compressed,
                end,
                start: None,
            };
            // The first ordinal belongs to the header and equals the retained prefix length.
            let first = segment.header()?;
            let meta: Value = serde_json::from_str(first.payload.get())?;
            if meta["id"] != owner.to_string() || meta["attached_thread"] == true {
                return Err(invalid());
            }
            restricted |= restricted_owner(&meta, scope)?;
            let parent = if meta["history_base"].is_null() {
                None
            } else {
                Some(serde_json::from_value::<Cut>(meta["history_base"].clone())?)
            };
            segment.start = match meta["history_mode"].as_str().unwrap_or("legacy") {
                "paginated" => Some(parent.map_or(0, |cut| cut.end_ordinal_exclusive)),
                "legacy" if parent.is_none() && end.is_none() => None,
                _ => return Err(invalid()),
            };
            if segment.start != first.ordinal {
                return Err(invalid());
            }
            if segments.is_empty() {
                primary = Some((first, metadata(meta, thread)?));
            }
            segments.push(segment);
            let Some(cut) = parent else {
                break;
            };
            if catalog.is_none() {
                catalog = Some(prefixes(home)?);
            }
            current = catalog
                .as_ref()
                .and_then(|map| map.get(&cut.thread_id))
                .and_then(Option::as_ref)
                .ok_or_else(invalid)?
                .clone();
            end = Some(cut);
        }
        let (mut header, mut meta) = primary.ok_or_else(invalid)?;
        let start = boundary(&meta)?;
        if let Some(start) = start {
            let mut retained = 1u64;
            let mut reached = 0;
            for segment in segments.iter().rev() {
                if reached >= start {
                    break;
                }
                segment.visit(|line| {
                    root.check_cancel()?;
                    let ordinal = line.ordinal.ok_or_else(invalid)?;
                    if ordinal >= start {
                        return Ok(false);
                    }
                    reached = ordinal + 1;
                    if keep(&line)? {
                        retained += 1;
                    }
                    Ok(true)
                })?;
            }
            if reached != start {
                return Err(invalid());
            }
            meta["subagent_history_start_ordinal"] = json!(retained);
        }
        if restricted {
            meta["transfer_scope"] = json!(scope_digest(scope)?);
        }
        header.payload = serde_json::value::to_raw_value(&meta)?;
        header.ordinal = header.ordinal.map(|_| 0);
        NativeHistory::capture_file(root, index, |writer| {
            let mut output = Output {
                writer,
                bytes: 0,
                ordinal: 0,
            };
            output.append(header)?;
            let mut references = References::default();
            for segment in segments.iter().rev() {
                segment.visit(|mut line| {
                    if keep(&line)? {
                        line.clean(None, &mut references)?;
                        output.append(line)?;
                    }
                    Ok(true)
                })?;
            }
            Ok(())
        })?;
    }
    capture.verify()
}

pub(super) fn prepare(
    root: &NativeStage,
    files: &[Thread],
    ids: &[Uuid],
    scope: &AccountScope,
    prepared: &mut PreparedHistory,
) -> io::Result<()> {
    let working = prepared.target.working_folder()?;
    let mappings = prepared.references.clone();
    for (index, (thread, id)) in files.iter().zip(ids).enumerate() {
        let input = NativeHistory::read_file(root, index)?;
        let segment = Segment {
            input,
            compressed: false,
            end: None,
            start: None,
        };
        let mut references = References::new(&mappings);
        prepared.stage(root, relative(*id)?, |writer| {
            let mut output = Output {
                writer,
                bytes: 0,
                ordinal: 0,
            };
            let mut start = 0;
            let mut segment = segment;
            let first = segment.header()?;
            segment.start = first.ordinal.map(|_| 0);
            segment.visit(|mut line| {
                if line.kind == "session_meta" {
                    let raw: Value = serde_json::from_str(line.payload.get())?;
                    if !raw["history_base"].is_null()
                        || !raw["account_scoped"].is_null()
                        || raw["attached_thread"] == true
                        || (raw["history_mode"] == "paginated") != line.ordinal.is_some()
                        || !matches!(
                            raw["history_mode"].as_str().unwrap_or("legacy"),
                            "legacy" | "paginated"
                        )
                    {
                        return Err(invalid());
                    }
                    let restricted = !raw["transfer_scope"].is_null();
                    if restricted && raw["transfer_scope"] != scope_digest(scope)? {
                        return Err(denied());
                    }
                    let mut meta = metadata(raw, thread)?;
                    start = boundary(&meta)?.unwrap_or(0);
                    if restricted {
                        meta["account_scoped"] = json!(true);
                        meta["creator_user_id"] = json!(scope.user);
                        meta["creator_account_id"] = json!(scope.account);
                        restricted_owner(&meta, scope)?;
                    }
                    meta["id"] = json!(id);
                    meta["session_id"] = json!(ids[0]);
                    meta["cwd"] = json!(working);
                    if let Some(parent) = thread.parent {
                        let parent = mappings.get(&parent.to_string()).ok_or_else(invalid)?;
                        meta["parent_thread_id"] = json!(parent);
                        if let Some(field) =
                            meta.pointer_mut("/source/subagent/thread_spawn/parent_thread_id")
                        {
                            *field = json!(parent);
                        }
                    }
                    line.payload = serde_json::value::to_raw_value(&meta)?;
                } else if keep(&line)? {
                    line.clean(Some(&working), &mut references)?;
                } else {
                    return Err(invalid());
                }
                output.append(line)?;
                Ok(true)
            })?;
            if output.ordinal < start {
                return Err(invalid());
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(super) fn check_owner(
    root: &NativeStage,
    prepared: &PreparedHistory,
    scope: &AccountScope,
) -> io::Result<()> {
    for index in 0..prepared.replay.len() {
        let input = prepared.staged_file(root, index)?;
        let segment = Segment {
            input,
            compressed: false,
            end: None,
            start: None,
        };
        let line = segment.header()?;
        let meta: Value = serde_json::from_str(line.payload.get())?;
        restricted_owner(&meta, scope)?;
    }
    Ok(())
}

fn restricted_owner(meta: &Value, scope: &AccountScope) -> io::Result<bool> {
    if meta["account_scoped"].is_null() || meta["account_scoped"] == false {
        return Ok(false);
    }
    if meta["account_scoped"] != true
        || meta["creator_user_id"].is_null() && meta["creator_account_id"].is_null()
    {
        return Err(denied());
    }
    for (key, expected) in [
        ("creator_user_id", &scope.user),
        ("creator_account_id", &scope.account),
    ] {
        if !meta[key].is_null()
            && meta[key]
                .as_str()
                .filter(|value| !value.is_empty())
                .is_none_or(|value| Some(value) != expected.as_deref())
        {
            return Err(denied());
        }
    }
    Ok(true)
}

fn scope_digest(scope: &AccountScope) -> io::Result<String> {
    if scope.user.is_none() && scope.account.is_none() {
        return Err(denied());
    }
    Ok(base16ct::lower::encode_string(&Sha256::digest(
        serde_json::to_vec(&(&scope.user, &scope.account))?,
    )))
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn metadata(mut meta: Value, thread: &Thread) -> io::Result<Value> {
    let parent = meta
        .get("parent_thread_id")
        .filter(|value| !value.is_null());
    let spawn = meta.pointer("/source/subagent/thread_spawn/parent_thread_id");
    if meta["id"] != thread.id.to_string()
        || !meta["timestamp"].is_string()
        || !meta["originator"].is_string()
        || !meta["cli_version"].is_string()
        || parent.or(spawn).cloned().unwrap_or(Value::Null) != json!(thread.parent)
        || spawn.is_some_and(|id| id != &json!(thread.parent))
    {
        return Err(invalid());
    }
    meta.as_object_mut().ok_or_else(invalid)?.retain(|key, _| {
        matches!(
            key.as_str(),
            "id" | "session_id"
                | "parent_thread_id"
                | "timestamp"
                | "originator"
                | "cli_version"
                | "source"
                | "thread_source"
                | "agent_nickname"
                | "agent_role"
                | "agent_type"
                | "agent_path"
                | "model_provider"
                | "base_instructions"
                | "history_mode"
                | "multi_agent_version"
                | "context_window"
                | "subagent_history_start_ordinal"
        )
    });
    Ok(meta)
}

fn boundary(meta: &Value) -> io::Result<Option<u64>> {
    meta.get("subagent_history_start_ordinal")
        .filter(|value| !value.is_null())
        .map(|value| value.as_u64().filter(|n| *n > 0).ok_or_else(invalid))
        .transpose()
}

fn keep(line: &Line) -> io::Result<bool> {
    match line.kind.as_str() {
        "session_meta" | "dynamic_tools_updated" | "world_state" => Ok(false),
        "event_msg" => {
            #[derive(Deserialize)]
            struct Event {
                #[serde(rename = "type")]
                kind: String,
            }
            let event: Event = serde_json::from_str(line.payload.get())?;
            Ok(!matches!(
                event.kind.as_str(),
                "thread_settings_applied"
                    | "session_configured"
                    | "thread_queue_changed"
                    | "request_permissions"
                    | "exec_approval_request"
                    | "apply_patch_approval_request"
                    | "auth_recovery_started"
                    | "auth_recovery_completed"
                    | "network_approval_resolved"
                    | "environment_connected"
                    | "environment_disconnected"
            ))
        }
        "response_item"
        | "compacted"
        | "turn_context"
        | "token_usage_record"
        | "retained_context"
        | "inter_agent_communication"
        | "inter_agent_communication_metadata"
        | "security_risk_score"
        | "realtime_item" => Ok(true),
        _ => Err(invalid()),
    }
}

impl Line {
    fn clean(&mut self, working: Option<&str>, references: &mut References<'_>) -> io::Result<()> {
        match self.kind.as_str() {
            "turn_context" => {
                let mut turn: Value = serde_json::from_str(self.payload.get())?;
                if !turn["model"].is_string() {
                    return Err(invalid());
                }
                turn.as_object_mut().ok_or_else(invalid)?.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "turn_id"
                            | "root_turn_id"
                            | "model"
                            | "comp_hash"
                            | "multi_agent_version"
                            | "effort"
                            | "summary"
                    )
                });
                // Turn context requires a historical policy. Supply an inert baseline.
                // The driver's normal resume determines the actual launch permissions.
                if let Some(working) = working {
                    turn["cwd"] = json!(working);
                    turn["approval_policy"] = json!("never");
                    turn["sandbox_policy"] = json!({"type":"read-only"});
                }
                self.payload = serde_json::value::to_raw_value(&turn)?;
            }
            "compacted" => {
                let mut compacted: BTreeMap<String, Box<RawValue>> =
                    serde_json::from_str(self.payload.get())?;
                compacted.remove("mcp_resource_origins");
                if let Some(raw) = compacted
                    .get_mut("resume_metadata")
                    .filter(|raw| raw.get() != "null")
                {
                    let mut resume: BTreeMap<String, Box<RawValue>> =
                        serde_json::from_str(raw.get())?;
                    resume.remove("spawn_environment_grant");
                    resume.remove("dynamic_tools");
                    *raw = serde_json::value::to_raw_value(&resume)?;
                }
                if let Some(raw) = compacted
                    .get_mut("replacement_history")
                    .filter(|raw| raw.get() != "null")
                {
                    let mut items: Vec<Box<RawValue>> = serde_json::from_str(raw.get())?;
                    for item in &mut items {
                        references.response(item)?;
                    }
                    *raw = serde_json::value::to_raw_value(&items)?;
                }
                self.payload = serde_json::value::to_raw_value(&compacted)?;
            }
            "response_item" => references.response(&mut self.payload)?,
            "event_msg" => references.event(&mut self.payload)?,
            _ => {}
        }
        Ok(())
    }
}

struct Output<'a> {
    writer: &'a mut dyn Write,
    bytes: u64,
    ordinal: u64,
}

impl Output<'_> {
    fn append(&mut self, mut line: Line) -> io::Result<()> {
        line.ordinal = line.ordinal.map(|_| self.ordinal);
        let bytes = serde_json::to_vec(&line)?;
        self.bytes += bytes.len() as u64 + 1;
        if bytes.len() > MAX_LINE || self.bytes > MAX_NATIVE_BYTES {
            return Err(invalid());
        }
        self.writer.write_all(&bytes)?;
        self.writer.write_all(b"\n")?;
        self.ordinal += 1;
        Ok(())
    }
}

pub(super) fn relative(id: Uuid) -> io::Result<PathBuf> {
    let (seconds, _) = id.get_timestamp().ok_or_else(invalid)?.to_unix();
    let time = jiff::Timestamp::from_second(i64::try_from(seconds).map_err(io::Error::other)?)
        .map_err(io::Error::other)?
        .to_zoned(jiff::tz::TimeZone::UTC);
    let stamp = time.strftime("%Y-%m-%dT%H-%M-%S");
    Ok(Path::new("sessions")
        .join(time.strftime("%Y/%m/%d").to_string())
        .join(format!("rollout-{stamp}-{id}.jsonl")))
}

fn identity(home: &Path, path: &Path) -> io::Result<(Uuid, Uuid, bool)> {
    let compressed = path.extension().is_some_and(|ext| ext == "zst");
    let plain = if compressed {
        path.with_extension("")
    } else {
        path.to_owned()
    };
    let (owner, id) = rollout_ids(home, &plain)?;
    Ok((
        Uuid::try_parse(owner).map_err(io::Error::other)?,
        Uuid::try_parse(id).map_err(io::Error::other)?,
        compressed,
    ))
}

// The immutable rollout ID of an old revert cannot be resolved by thread/read.
// Index only provider filenames. Never read an unrelated conversation to find a prefix.
fn prefixes(home: &Path) -> io::Result<BTreeMap<Uuid, Option<PathBuf>>> {
    let root = CopyRoot::open(home)?;
    let mut entries = BTreeMap::new();
    let mut pending = vec![
        (home.join("archived_sessions"), 0),
        (home.join("sessions"), 3),
    ];
    let mut count = 0;
    while let Some((folder, depth)) = pending.pop() {
        let Some(held) = root.folder_if_present(&folder)? else {
            continue;
        };
        for name in held.entry_names()? {
            count += 1;
            if count > 1_000_000 {
                return Err(invalid());
            }
            let name = name?;
            let path = folder.join(&name);
            if depth > 0 {
                if name.to_str().is_some_and(|text| {
                    text.len() == if depth == 3 { 4 } else { 2 }
                        && text.bytes().all(|b| b.is_ascii_digit())
                }) {
                    pending.push((path, depth - 1));
                }
            } else if let Ok((_, id, _)) = identity(home, &path) {
                entries
                    .entry(id)
                    .and_modify(|prior| *prior = None)
                    .or_insert(Some(path));
            }
        }
    }
    Ok(entries)
}
