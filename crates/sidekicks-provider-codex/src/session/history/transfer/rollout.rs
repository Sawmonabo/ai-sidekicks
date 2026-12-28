//! Preserve native helper forks while making a relocated tree independent of other sessions.
//! A retained prefix's byte and ordinal boundaries must agree before and after relocation.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Seek as _, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sidekicks_provider::driver::import::transfer::{
    MAX_NATIVE_BYTES, NativeCapture, NativeFile, NativeHistory, NativeStage, PreparedHistory,
    visit_records,
};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use uuid::Uuid;

use super::references::References;
use super::scope::Restrictions;
use super::{Proof, Thread, goals, images, invalid};
use crate::auth_status::AccountScope;
use crate::telemetry::rollouts::fallback::rollout_ids;

mod branch;

pub(super) use branch::count as branch_count;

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
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<Box<RawValue>>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Cut {
    thread_id: Uuid,
    end_ordinal_exclusive: u64,
    end_byte_offset: u64,
}

struct Segment {
    input: NativeFile,
    owner: Option<(Uuid, Uuid)>,
    compressed: bool,
    end: Option<Cut>,
    start: Option<u64>,
}

impl Segment {
    fn new(input: NativeFile, compressed: bool, end: Option<Cut>) -> Self {
        Self {
            input,
            compressed,
            end,
            owner: None,
            start: None,
        }
    }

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
                || first && line.kind != "session_meta"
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
    let mut ends = BTreeMap::<Uuid, (&Path, u64)>::new();
    let parents: BTreeMap<_, _> = files
        .iter()
        .map(|(thread, _)| (thread.id, thread.parent))
        .collect();
    for (index, (thread, path)) in files.iter().enumerate() {
        let mut segments = Vec::new();
        let mut seen = HashSet::new();
        let mut end: Option<Cut> = None;
        let mut current = path.clone();
        let mut restrictions = Restrictions::default();
        let mut primary = None;
        let mut base = None;
        let mut detached = None;
        let mut previous = None;
        loop {
            root.check_cancel()?;
            let (owner, rollout, compressed) = identity(home, &current)?;
            if end.map_or(thread.id != owner, |cut| cut.thread_id != rollout)
                || !seen.insert(rollout)
                || segments.len() >= MAX_SEGMENTS
            {
                return Err(invalid());
            }
            let mut segment = Segment::new(capture.open(&current)?, compressed, end);
            // The first ordinal belongs to the header and equals the retained prefix length.
            let first = segment.header()?;
            let mut meta: Value = serde_json::from_str(first.payload.get())?;
            if meta["id"] != owner.to_string()
                || meta["attached_thread"] == true
                || first.images.is_some()
            {
                return Err(invalid());
            }
            let session = meta
                .get("session_id")
                .map(|id| serde_json::from_value::<Uuid>(id.clone()))
                .transpose()?
                .unwrap_or(owner);
            segment.owner = Some((owner, session));
            if parents.contains_key(&owner)
                && !meta["session_id"].is_null()
                && session != files[0].0.id
            {
                return Err(invalid());
            }
            if let Some((prior, fork)) = previous
                && prior != owner
                && fork != Some(owner)
            {
                // A revert can pass over the immediate parent, but cannot select
                // an unrelated rollout, even if its byte and ordinal cuts align.
                branch::require_ancestor(&parents, prior, owner)?;
            }
            let fork = meta
                .get("forked_from_id")
                .filter(|value| !value.is_null())
                .map(|id| serde_json::from_value::<Uuid>(id.clone()))
                .transpose()?;
            previous = Some((owner, fork));
            if segments.is_empty() {
                thread.creator.restore(&mut meta)?;
            }
            if owner != rollout && meta["account_scoped"] != true {
                // Older reverts can lose the discovery marker. Codex also consults
                // the first physical rollout of this same thread in that case.
                if catalog.is_none() {
                    catalog = Some(prefixes(home)?);
                }
                let original = catalog
                    .as_ref()
                    .and_then(|map| map.get(&owner))
                    .and_then(Option::as_ref)
                    .ok_or_else(invalid)?;
                let (source, _, compressed) = identity(home, original)?;
                if source != owner {
                    return Err(invalid());
                }
                let first = Segment::new(capture.open(original)?, compressed, None).header()?;
                let original: Value = serde_json::from_str(first.payload.get())?;
                if original["id"] != owner.to_string() {
                    return Err(invalid());
                }
                restrictions.include(&original, scope)?;
                if original["account_scoped"] == true {
                    meta["account_scoped"] = json!(true);
                }
                // A revert can also drop individual creator tags. For an
                // unscoped thread they are provenance, never a payer guard.
                for key in ["creator_user_id", "creator_account_id"] {
                    if meta[key].is_null() && !original[key].is_null() {
                        meta[key] = original[key].clone();
                    }
                }
            }
            restrictions.include(&meta, scope)?;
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
            // Reverts of the child can be folded into its own suffix. Keep the real
            // parent reference so Codex applies its child retention rules on resume.
            if let Some(cut) = end
                && thread.parent.is_some()
                && owner != thread.id
                && detached.is_none()
            {
                if let Some(&(selected, parent_end)) = ends.get(&owner)
                    && thread.parent == Some(owner)
                    && selected == current.as_path()
                {
                    segment.visit(|_| {
                        root.check_cancel()?;
                        Ok(true)
                    })?;
                    segment.end = None;
                    let mut suffix = 0;
                    segment.visit(|line| {
                        root.check_cancel()?;
                        if line.ordinal >= Some(cut.end_ordinal_exclusive) && keep(&line)? {
                            suffix += 1;
                        }
                        Ok(true)
                    })?;
                    base = Some(parent_end.checked_sub(suffix).ok_or_else(invalid)?);
                    break;
                }
                // Revert can point into a grandparent's segment before the
                // immediate parent's first local record.
                branch::require_ancestor(&parents, thread.id, owner)?;
                detached = Some(segments.len());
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
        let historical = detached
            .map(|start| branch::length(root, &segments[start..]))
            .transpose()?;
        if let Some(end) = historical {
            meta["transfer_prefix"] = json!(end);
        }
        if let Some(end) = base.or(historical) {
            if meta["forked_from_id"] != json!(thread.parent)
                || !meta["subagent_history_start_ordinal"].is_null()
                || end == 0
            {
                return Err(invalid());
            }
            meta["forked_from_ordinal_exclusive"] = json!(end);
        }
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
        meta["transfer_scope"] = serde_json::to_value(restrictions)?;
        if let Some(goal) = &thread.goal {
            goal.attach(home, &mut capture, &mut meta)?;
        }
        header.payload = serde_json::value::to_raw_value(&meta)?;
        header.ordinal = header.ordinal.map(|_| base.unwrap_or(0));
        NativeHistory::capture_file(root, index, |writer| {
            let mut output = Output {
                writer,
                bytes: 0,
                ordinal: base.unwrap_or(0),
            };
            output.append(header)?;
            let mut references = References::default();
            for segment in segments.iter().rev() {
                segment.visit(|mut line| {
                    root.check_cancel()?;
                    if keep(&line)? {
                        if let Some(images) = line.images.take() {
                            let mut value = serde_json::to_value(&line)?;
                            images::restore(
                                home,
                                root,
                                segment.owner.ok_or_else(invalid)?,
                                &mut value,
                                &images,
                                MAX_LINE,
                            )?;
                            line = serde_json::from_value(value)?;
                        }
                        line.clean(None, &mut references)?;
                        output.append(line)?;
                    }
                    Ok(true)
                })?;
            }
            // Splitting a detached prefix restores one more physical header.
            let end = output.ordinal + u64::from(historical.is_some());
            ends.insert(thread.id, (path, end));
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
    let mut staged = BTreeMap::new();
    let mut additional = ids[files.len()..].iter();
    let mut next_index = 0;
    for (index, (thread, id)) in files.iter().zip(ids).enumerate() {
        let input = NativeHistory::read_file(root, index)?;
        let mut segment = Segment::new(input, false, None);
        let first = segment.header()?;
        segment.start = first.ordinal;
        let mut references = References::new(&mappings);
        let meta: Value = serde_json::from_str(first.payload.get())?;
        let detached = !meta["transfer_prefix"].is_null();
        let base = if detached {
            let parent = thread.parent.ok_or_else(invalid)?;
            let prefix = branch::Prefix {
                parent: staged.get(&parent).copied().ok_or_else(invalid)?,
                rollout: *additional.next().ok_or_else(invalid)?,
                segment: &segment,
                scope,
                working: &working,
            };
            next_index += 1;
            Some(prefix.stage(root, prepared, &mut references)?)
        } else if let Some(end) = first.ordinal.filter(|ordinal| *ordinal > 0) {
            let parent = thread.parent.ok_or_else(invalid)?;
            let (parent_index, parent_id, _) = staged.get(&parent).copied().ok_or_else(invalid)?;
            Some(parent_cut(root, prepared, parent_index, parent_id, end)?)
        } else {
            None
        };
        prepared.stage(
            root,
            relative(*id, thread.archived_at.is_some())?,
            |writer| {
                let mut output = Output {
                    writer,
                    bytes: 0,
                    ordinal: base.map_or(0, |cut| cut.end_ordinal_exclusive),
                };
                let mut start = 0;
                let mut header_seen = false;
                segment.visit(|mut line| {
                    root.check_cancel()?;
                    if line.images.is_some() {
                        return Err(invalid());
                    }
                    if line.kind == "session_meta" {
                        if header_seen {
                            return Err(invalid());
                        }
                        header_seen = true;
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
                        let restrictions: Restrictions =
                            serde_json::from_value(raw["transfer_scope"].clone())?;
                        let mut meta = metadata(raw, thread)?;
                        if let Some(base) = base {
                            if meta["forked_from_id"] != json!(thread.parent)
                                || meta["forked_from_ordinal_exclusive"]
                                    != base.end_ordinal_exclusive
                                || !meta["subagent_history_start_ordinal"].is_null()
                            {
                                return Err(invalid());
                            }
                            meta["history_base"] = json!(base);
                        }
                        if let Some(fork) = meta["forked_from_id"].as_str() {
                            let origin = Uuid::try_parse(fork).map_err(io::Error::other)?;
                            if origin == thread.id || thread.parent.is_some_and(|id| id != origin) {
                                return Err(invalid());
                            }
                            if let Some(mapped) = mappings.get(fork) {
                                meta["forked_from_id"] = json!(mapped);
                            }
                        }
                        start = boundary(&meta)?.unwrap_or(0);
                        restrictions.restore(&mut meta, scope)?;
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
                    } else if detached
                        && base.is_some_and(|cut| line.ordinal < Some(cut.end_ordinal_exclusive))
                    {
                        // Already written in the immutable branch.
                        return Ok(true);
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
            },
        )?;
        staged.insert(thread.id, (next_index, *id, thread.archived_at.is_some()));
        next_index += 1;
    }
    if additional.next().is_some() {
        return Err(invalid());
    }
    // Keep the rollout indexes stable, even when an earlier thread has an attachment.
    for (index, (thread, id)) in files.iter().zip(ids).enumerate() {
        root.check_cancel()?;
        let segment = Segment::new(NativeHistory::read_file(root, index)?, false, None);
        let header = segment.header()?;
        let mut meta: Value = serde_json::from_str(header.payload.get())?;
        let proof = Proof {
            turns: thread.replay.clone(),
            goal: goals::prepare(root, prepared, *id, meta["transfer_goal"].take())?,
            parent: thread
                .parent
                .map(|parent| {
                    mappings
                        .get(&parent.to_string())
                        .cloned()
                        .ok_or_else(invalid)
                })
                .transpose()?,
            status: thread.status,
            archived_at: thread.archived_at,
        };
        if prepared
            .replay
            .insert(id.to_string(), serde_json::to_string(&proof)?)
            .is_some()
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn parent_cut(
    root: &NativeStage,
    prepared: &PreparedHistory,
    index: usize,
    thread_id: Uuid,
    end_ordinal_exclusive: u64,
) -> io::Result<Cut> {
    let parent = prepared.staged_file(root, index)?;
    let mut end = None;
    visit_records(parent.reader(), MAX_LINE, |bytes, offset| {
        root.check_cancel()?;
        let line: Line = serde_json::from_slice(bytes)?;
        if line.ordinal.and_then(|ordinal| ordinal.checked_add(1)) == Some(end_ordinal_exclusive) {
            end = Some(offset);
        }
        Ok(end.is_none())
    })?;
    parent.verify()?;
    Ok(Cut {
        thread_id,
        end_ordinal_exclusive,
        end_byte_offset: end.ok_or_else(invalid)?,
    })
}

pub(super) fn check_owner(
    root: &NativeStage,
    prepared: &PreparedHistory,
    scope: &AccountScope,
) -> io::Result<()> {
    let mut pending = prepared
        .replay
        .keys()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let mut index = 0;
    while !pending.is_empty() {
        let input = prepared.staged_file(root, index)?;
        let segment = Segment::new(input, false, None);
        let line = segment.header()?;
        let meta: Value = serde_json::from_str(line.payload.get())?;
        Restrictions::default().include(&meta, scope)?;
        pending.remove(meta["id"].as_str().ok_or_else(invalid)?);
        index += 1;
    }
    Ok(())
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
    // Scoped identities are already bound by the transfer digest and can
    // only be restored from the matching destination login.
    let scoped = meta["account_scoped"] == true;
    meta.as_object_mut().ok_or_else(invalid)?.retain(|key, _| {
        if matches!(key.as_str(), "creator_user_id" | "creator_account_id") {
            return !scoped;
        }
        matches!(
            key.as_str(),
            "id" | "session_id"
                | "forked_from_id"
                | "forked_from_ordinal_exclusive"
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
                "session_configured"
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
                    // A bounded replay may start here after the original settings event.
                    // Keep just the owner of the checkpoint, never a callable catalog.
                    if let Some(tools) = resume.get_mut("dynamic_tools")
                        && tools.get() != "null"
                    {
                        let snapshot: Value = serde_json::from_str(tools.get())?;
                        let mut owner = snapshot["thread_id"].clone();
                        if !owner.is_string() {
                            return Err(invalid());
                        }
                        references.reference(&mut owner);
                        *tools = serde_json::value::to_raw_value(
                            &json!({"thread_id":owner, "tools":[]}),
                        )?;
                    }
                    *raw = serde_json::value::to_raw_value(&resume)?;
                }
                if let Some(raw) = compacted.get_mut("retained_context")
                    && raw.get() != "null"
                {
                    let mut retained: Value = serde_json::from_str(raw.get())?;
                    if let Some(owner) = retained.pointer_mut("/message_retention/thread_id")
                        && references.reference(owner)
                    {
                        *raw = serde_json::value::to_raw_value(&retained)?;
                    }
                }
                for key in ["replacement_history", "guardian_history"] {
                    let Some(raw) = compacted.get_mut(key).filter(|raw| raw.get() != "null") else {
                        continue;
                    };
                    let mut items: Vec<Box<RawValue>> = serde_json::from_str(raw.get())?;
                    for item in &mut items {
                        references.response(item)?;
                    }
                    *raw = serde_json::value::to_raw_value(&items)?;
                }
                self.payload = serde_json::value::to_raw_value(&compacted)?;
            }
            "response_item" => references.response(&mut self.payload)?,
            "event_msg" => references.event(&mut self.payload, working)?,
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

pub(super) fn relative(id: Uuid, archived: bool) -> io::Result<PathBuf> {
    rollout_path(id, None, archived)
}

fn rollout_path(id: Uuid, branch: Option<Uuid>, archived: bool) -> io::Result<PathBuf> {
    let (seconds, _) = id.get_timestamp().ok_or_else(invalid)?.to_unix();
    // Native filename fallback selects the newest timestamp for a thread.
    let seconds = i64::try_from(seconds).map_err(io::Error::other)? - i64::from(branch.is_some());
    let time = jiff::Timestamp::from_second(seconds)
        .map_err(io::Error::other)?
        .to_zoned(jiff::tz::TimeZone::UTC);
    let stamp = time.strftime("%Y-%m-%dT%H-%M-%S");
    let suffix = branch
        .map(|rollout| format!("_{rollout}"))
        .unwrap_or_default();
    let folder = if archived {
        PathBuf::from("archived_sessions")
    } else {
        Path::new("sessions").join(time.strftime("%Y/%m/%d").to_string())
    };
    Ok(folder.join(format!("rollout-{stamp}-{id}{suffix}.jsonl")))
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
