//! Select Claude's surviving branch before projecting any bodies. Compaction and
//! split-response rules informed by claude-agent-sdk-rust 3.0.0, see the crate's MIT notice.

use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use serde::Deserialize;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::driver::import::terminal::TurnPosition;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::lenient_object;
use tokio::io::{AsyncRead, AsyncReadExt as _};

use super::lines::read_stream;
use super::{ClaudeConversationOutline, ConversationEntry, MessageContent};
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Links {
    #[serde(default, deserialize_with = "read_lenient")]
    pub(super) is_compact_summary: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    agent_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    team_name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    subtype: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    compact_metadata: Option<Compact>,
    #[serde(
        default,
        deserialize_with = "read_lenient",
        rename = "sourceToolAssistantUUID"
    )]
    source: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    leaf_uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    explicit: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Compact {
    #[serde(default, deserialize_with = "read_lenient")]
    preserved_messages: Option<Preserved>,
    #[serde(default, deserialize_with = "read_lenient")]
    preserved_segment: Option<Preserved>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Preserved {
    anchor_uuid: String,
    head_uuid: Option<String>,
    tail_uuid: Option<String>,
    uuids: Option<Vec<String>>,
}

lenient_object!(Compact, Preserved);

pub(super) struct Row {
    pub(super) id: String,
    pub(super) parent: Option<String>,
    pub(super) digest: blake3::Hash,
    pub(super) offset: u64,
    pub(super) length: usize,
    pub(super) progress: bool,
    prompt: bool,
    message: bool,
    copied: Option<String>,
    writer: Option<String>,
    response: Option<String>,
    calls: Vec<String>,
    results: Vec<String>,
    source: Option<String>,
    generation: usize,
}

/// The first pass holds only identity, links and source locations.
#[derive(Default)]
pub(super) struct ChainLinks {
    // Only the explicitly selected agent-<id>.jsonl has a sidechain of its own.
    agent: Option<SubagentId>,
    rows: HashMap<String, Row>,
    order: Vec<String>,
    preserved: Vec<Preserved>,
    boundary: Option<jiff::Timestamp>,
    // A cut in an earlier generation still has to belong to the branch that
    // was current when it was compacted. Dead branches survive in the file.
    tips: Vec<Option<String>>,
    generation: usize,
    tip: Option<String>,
    bytes: u64,
    hash: blake3::Hasher,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The Claude Code conversation has incomplete or changed message links.",
    )
}

impl ChainLinks {
    pub(super) fn record(&mut self, entry: ConversationEntry, text: &str) {
        let offset = self.bytes;
        self.bytes += text.len() as u64 + 1;
        self.hash.update(text.as_bytes()).update(b"\n");
        if let Some(agent) = &self.agent {
            if entry
                .links
                .agent_id
                .as_deref()
                .is_some_and(|id| id != agent.as_str())
            {
                return;
            }
        } else if entry.sidechain == Some(true)
            || entry
                .links
                .team_name
                .as_ref()
                .is_some_and(|name| !name.is_empty())
        {
            return;
        }
        let kind = entry.entry_type.as_deref();
        if self.agent.is_none() && kind == Some("last-prompt") && entry.links.explicit == Some(true)
        {
            self.tip = entry.links.leaf_uuid;
            return;
        }
        if !matches!(
            kind,
            Some("user" | "assistant" | "progress" | "system" | "attachment")
        ) {
            return;
        }
        let Some(id) = entry.uuid.as_ref().filter(|s| !s.is_empty()).cloned() else {
            return;
        };
        let message = matches!(kind, Some("user" | "assistant"));
        let prompt = entry.is_person_prompt();
        let at = entry.timestamp();
        let mut parent = entry.parent_uuid.filter(|s| !s.is_empty());
        if kind == Some("system") && entry.links.subtype.as_deref() == Some("compact_boundary") {
            if let Some(saved) = entry
                .links
                .compact_metadata
                .and_then(|meta| meta.preserved_messages.or(meta.preserved_segment))
            {
                self.preserved.push(saved);
            } else {
                self.boundary = at;
                self.tips.push(self.tip.clone());
                self.generation += 1;
            }
        } else if parent.is_some()
            && parent == entry.links.source
            && at.is_some()
            && at <= self.boundary
        {
            parent = self.order.last().cloned();
        }
        let (mut response, mut calls, mut results) = (None, Vec::new(), Vec::new());
        if let Some(body) = entry.message {
            if kind == Some("assistant") {
                response = body.id.filter(|s| !s.is_empty());
            }
            if let Some(MessageContent::Blocks {
                calls: opened,
                results: closed,
                ..
            }) = body.content
            {
                calls = opened;
                results = closed;
            }
        }
        // A late api_error or progress notification may point into an abandoned
        // branch. It cannot select a different conversation.
        if message
            || (self.agent.is_none()
                && entry
                    .attachment
                    .is_some_and(|a| a.queued_command_id().is_some()))
        {
            self.tip = Some(id.clone());
        }
        if !self.rows.contains_key(&id) {
            self.order.push(id.clone());
        }
        self.rows.insert(
            id.clone(),
            Row {
                id,
                parent,
                digest: blake3::hash(text.as_bytes()),
                offset,
                length: text.len(),
                prompt,
                message: message
                    && entry.is_meta != Some(true)
                    && entry.links.is_compact_summary != Some(true),
                copied: entry.forked_from.and_then(|original| original.session_id),
                progress: kind == Some("progress"),
                writer: entry.links.agent_id,
                response,
                calls,
                results,
                source: entry.links.source,
                generation: self.generation,
            },
        );
    }

    fn relink(&mut self) -> io::Result<()> {
        // Reattach the preserved segment above later descendants of its anchor.
        // logicalParentUuid records ancestry, never an active parent.
        let mut children = HashMap::<String, HashSet<String>>::new();
        for saved in &self.preserved {
            children.entry(saved.anchor_uuid.clone()).or_default();
        }
        if children.is_empty() {
            return Ok(());
        }
        for row in self.rows.values() {
            if let Some(set) = row.parent.as_ref().and_then(|id| children.get_mut(id)) {
                set.insert(row.id.clone());
            }
        }
        for saved in std::mem::take(&mut self.preserved) {
            let anchor = saved.anchor_uuid;
            let mut previous = anchor.clone();
            let mut rest = children.get(&anchor).cloned().unwrap_or_default();
            let mut attach = |id: &str, parent: &str| -> io::Result<()> {
                let row = self.rows.get_mut(id).ok_or_else(invalid)?;
                if let Some(set) = row.parent.as_ref().and_then(|p| children.get_mut(p)) {
                    set.remove(id);
                }
                if let Some(set) = children.get_mut(parent) {
                    set.insert(id.to_owned());
                }
                row.parent = Some(parent.to_owned());
                Ok(())
            };
            if let Some(ids) = saved.uuids {
                for id in ids {
                    rest.remove(&id);
                    attach(&id, &previous)?;
                    previous = id;
                }
            } else {
                let head = saved.head_uuid.ok_or_else(invalid)?;
                rest.remove(&head);
                attach(&head, &anchor)?;
                previous = saved.tail_uuid.ok_or_else(invalid)?;
            }
            for id in rest {
                attach(&id, &previous)?;
            }
        }
        Ok(())
    }

    pub(super) fn active(self) -> io::Result<ActiveChain> {
        self.through(None)
    }

    pub(super) fn through_turn(self, prompt: &str) -> io::Result<ActiveChain> {
        self.select(Some(prompt), true)
    }

    pub(super) fn through(self, cut: Option<&str>) -> io::Result<ActiveChain> {
        self.select(cut, false)
    }

    fn select(mut self, cut: Option<&str>, full_turn: bool) -> io::Result<ActiveChain> {
        if let Some(id) = cut
            && let Some(target) = self.rows.get(id)
            && target.generation < self.generation
        {
            let generation = target.generation;
            self.tip.clone_from(&self.tips[generation]);
            self.rows.retain(|_, row| row.generation <= generation);
            self.preserved
                .retain(|p| self.rows.contains_key(&p.anchor_uuid));
        }
        self.relink()?;
        let mut branch = Vec::new();
        let mut next = self.tip;
        while let Some(id) = next.as_ref() {
            let row = self.rows.remove(id).ok_or_else(invalid)?;
            next.clone_from(&row.parent);
            branch.push(row);
        }
        branch.reverse();
        let (mut rows, hidden_results) = with_siblings(branch, self.rows, self.order);
        if let Some(id) = cut {
            let index = rows
                .iter()
                .position(|row| row.id == id)
                .ok_or_else(invalid)?;
            let end = if full_turn {
                if !rows[index].prompt {
                    return Err(invalid());
                }
                rows.iter()
                    .enumerate()
                    .skip(index + 1)
                    .take_while(|(_, row)| !row.prompt)
                    .filter(|(_, row)| row.message)
                    .map(|(i, _)| i)
                    .last()
                    .unwrap_or(index)
            } else {
                index
            };
            rows.truncate(end + 1);
        }
        let positions = rows
            .iter_mut()
            .enumerate()
            .map(|(index, row)| (row.id.clone(), index))
            .collect();
        Ok(ActiveChain {
            rows,
            hidden_results,
            positions,
            bytes: self.bytes,
            hash: self.hash.finalize(),
        })
    }
}

// Each message block has a separate entry ID. Include siblings of a retained
// assistant response, and only results attributable to the same writer and generation.
fn with_siblings(
    branch: Vec<Row>,
    mut others: HashMap<String, Row>,
    order: Vec<String>,
) -> (Vec<Row>, HashSet<String>) {
    enum Answer {
        Branch,
        Sibling,
    }
    let scope = |row: &Row, id: &str| (row.generation, row.writer.clone(), id.to_owned());
    let mut responses = HashMap::new();
    for (index, row) in branch.iter().enumerate() {
        if let Some(id) = &row.response {
            responses.insert(scope(row, id), index);
        }
    }
    let mut calls = HashMap::new();
    let mut assistants = HashMap::new();
    let mut answered = HashMap::new();
    let mut hidden_results = HashSet::new();
    let mut register = |index: usize, row: &Row| {
        if row.response.is_some() {
            assistants.insert(scope(row, &row.id), index);
        }
        for id in &row.calls {
            calls
                .entry(scope(row, id))
                .and_modify(|owner: &mut Option<(usize, String)>| *owner = None)
                .or_insert_with(|| Some((index, row.id.clone())));
        }
    };
    for (index, row) in branch.iter().enumerate() {
        register(index, row);
        answered.extend(
            row.results
                .iter()
                .map(|id| (scope(row, id), Answer::Branch)),
        );
    }
    let mut added = HashMap::<usize, Vec<Row>>::new();
    for id in &order {
        let Some(row) = others.get(id) else { continue };
        let Some(index) = row
            .response
            .as_ref()
            .and_then(|response| responses.get(&scope(row, response)))
        else {
            continue;
        };
        register(*index, row);
        if let Some(sibling) = others.remove(id) {
            added.entry(*index).or_default().push(sibling);
        }
    }
    for id in order {
        let Some(row) = others.remove(&id) else {
            continue;
        };
        if row.results.is_empty() {
            continue;
        }
        if row
            .results
            .iter()
            .any(|id| answered.contains_key(&scope(&row, id)))
        {
            // Display skips the whole row on any overlap. For replay a direct
            // branch answer wins, but every other block can contradict a
            // sibling chosen before or after this row.
            for id in &row.results {
                let key = scope(&row, id);
                if !matches!(answered.get(&key), Some(Answer::Branch))
                    && let Some(Some((_, opening))) = calls.get(&key)
                    && row.source.as_ref().is_none_or(|source| source == opening)
                {
                    hidden_results.insert(id.clone());
                }
            }
            continue;
        }
        let owner = row
            .source
            .iter()
            .chain(row.parent.iter())
            .find_map(|id| assistants.get(&scope(&row, id)).copied())
            .or_else(|| {
                row.results.iter().find_map(|id| {
                    calls
                        .get(&scope(&row, id))?
                        .as_ref()
                        .map(|(index, _)| *index)
                })
            });
        if let Some(index) = owner {
            answered.extend(
                row.results
                    .iter()
                    .map(|id| (scope(&row, id), Answer::Sibling)),
            );
            added.entry(index).or_default().push(row);
        }
    }
    let mut rows = Vec::with_capacity(branch.len());
    for (index, row) in branch.into_iter().enumerate() {
        rows.push(row);
        if let Some(extra) = added.remove(&index) {
            rows.extend(extra);
        }
    }
    (rows, hidden_results)
}

/// Entry IDs in provider order. No message body is retained in this index.
pub(super) struct ActiveChain {
    pub(super) rows: Vec<Row>,
    hidden_results: HashSet<String>,
    positions: HashMap<String, usize>,
    pub(super) bytes: u64,
    pub(super) hash: blake3::Hash,
}

/// Consume exactly the selected extent. A partial, malformed or oversized
/// line can conceal both a branch change and a new tip.
pub(super) async fn scan<E>(
    input: impl AsyncRead + Unpin,
    path: &Path,
    length: u64,
    mut visit: impl FnMut(ConversationEntry, &str) -> Result<(), E>,
    failure: impl Fn(io::Error) -> E,
) -> Result<blake3::Hash, E> {
    let mut bytes = 0;
    let mut digest = blake3::Hasher::new();
    let mut error = None;
    let end = read_stream::<ConversationEntry>(input.take(length), path, 0, |line| {
        let entry = line.entry;
        if !line.is_terminated
            || entry.entry_type.as_deref().is_none_or(str::is_empty)
            || (matches!(entry.entry_type.as_deref(), Some("user" | "assistant"))
                && (entry.uuid.as_deref().is_none_or(str::is_empty)
                    || entry
                        .message
                        .as_ref()
                        .is_none_or(|message| message.content.is_none())))
        {
            return ControlFlow::Break(());
        }
        bytes += line.text.len() as u64 + 1;
        digest.update(line.text.as_bytes()).update(b"\n");
        if let Err(cause) = visit(entry, line.text) {
            error = Some(cause);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .await
    .map_err(&failure)?;
    if let Some(error) = error {
        return Err(error);
    }
    if end != length || bytes != length {
        return Err(failure(invalid()));
    }
    Ok(digest.finalize())
}

async fn scan_file(
    file: &Path,
    visit: impl FnMut(ConversationEntry, &str) -> io::Result<()>,
) -> io::Result<blake3::Hash> {
    let input = tokio::fs::File::open(file).await?;
    let before = input.metadata().await?;
    let digest = scan(input, file, before.len(), visit, std::convert::identity).await?;
    let after = tokio::fs::metadata(file).await?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(invalid());
    }
    Ok(digest)
}

pub(super) async fn active_chain(
    file: &Path,
    agent: Option<&SubagentId>,
) -> io::Result<ActiveChain> {
    let mut links = ChainLinks {
        agent: agent.cloned(),
        ..ChainLinks::default()
    };
    scan_file(file, |entry, text| {
        links.record(entry, text);
        Ok(())
    })
    .await?;
    links.active()
}

impl ActiveChain {
    pub(super) fn source(&self) -> Option<&str> {
        self.rows.iter().find_map(|row| row.copied.as_deref())
    }

    pub(super) fn is_copy(&self) -> bool {
        self.rows
            .iter()
            .rev()
            .find(|row| row.message)
            .is_some_and(|row| row.copied.is_some())
    }

    pub(super) fn outline(&self) -> ClaudeConversationOutline {
        let mut outline = ClaudeConversationOutline::default();
        let mut last = None;
        for row in self.rows.iter().filter(|row| row.message) {
            if row.prompt {
                if !outline.prompt_uuids.is_empty()
                    && let Some(id) = last.take()
                {
                    outline.turn_end_uuids.push(id);
                }
                outline.prompt_uuids.push(row.id.clone());
            }
            last = Some(row.id.clone());
        }
        if !outline.prompt_uuids.is_empty()
            && let Some(id) = last
        {
            outline.turn_end_uuids.push(id);
        }
        outline
    }

    pub(super) fn selected(&self, position: &TurnPosition) -> Option<(String, Option<String>)> {
        let mut selected = None;
        let mut previous = None;
        for (index, row) in self.rows.iter().rev().filter(|row| row.prompt).enumerate() {
            if position.matches(&row.id, index as u64 + 1) {
                return Some((row.id.clone(), previous));
            }
            let following = previous.replace(row.id.clone());
            if matches!(position, TurnPosition::Latest(_)) {
                selected = Some((row.id.clone(), following));
            }
        }
        selected
    }

    // A result in a sibling or compacted branch must still belong to this
    // one invocation. Repeated ids cannot prove which answer was returned.
    pub(super) fn result_row(&self, call: &str) -> Option<&str> {
        if self.hidden_results.contains(call) {
            return None;
        }
        let mut opened = None;
        let mut answered = None;
        for row in &self.rows {
            for id in &row.calls {
                if id == call && opened.replace(row).is_some() {
                    return None;
                }
            }
            for id in &row.results {
                if id != call {
                    continue;
                }
                let owner = opened?;
                if answered.is_some()
                    || row.id == owner.id
                    || row.writer != owner.writer
                    || row.generation != owner.generation
                    || row
                        .source
                        .as_ref()
                        .is_some_and(|source| source != &owner.id)
                {
                    return None;
                }
                answered = Some(row.id.as_str());
            }
        }
        answered
    }

    pub(super) fn position(&self, id: &str) -> Option<usize> {
        self.positions.get(id).copied()
    }

    pub(super) async fn visit(
        &self,
        file: &Path,
        mut visit: impl FnMut(ConversationEntry, &str) -> ControlFlow<()>,
    ) -> io::Result<()> {
        let mut reader = OrderedRead::default();
        let mut stopped = false;
        let digest = scan_file(file, |entry, text| {
            if !stopped {
                reader.take(self, entry, text, |entry, text| {
                    stopped = visit(entry, text).is_break();
                    Ok(!stopped)
                })?;
            }
            Ok(())
        })
        .await?;
        if digest != self.hash || (!stopped && !reader.complete(self)) {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Buffer only entries physically before their new parent after a compaction.
/// Refuse rather than retain unbounded bodies or return a partial chain.
#[derive(Default)]
pub(super) struct OrderedRead {
    next: usize,
    offset: u64,
    pending: HashMap<usize, (ConversationEntry, String)>,
    bytes: usize,
}

impl OrderedRead {
    pub(super) fn complete(&self, chain: &ActiveChain) -> bool {
        self.next == chain.rows.len()
    }
    pub(super) fn take(
        &mut self,
        chain: &ActiveChain,
        entry: ConversationEntry,
        text: &str,
        mut visit: impl FnMut(ConversationEntry, &str) -> io::Result<bool>,
    ) -> io::Result<()> {
        let offset = self.offset;
        self.offset += text.len() as u64 + 1;
        let Some(rank) = entry.uuid.as_deref().and_then(|id| chain.position(id)) else {
            return Ok(());
        };
        let row = &chain.rows[rank];
        if row.offset != offset {
            return Ok(());
        }
        if row.digest != blake3::hash(text.as_bytes()) {
            return Err(invalid());
        }
        if rank != self.next {
            self.bytes += text.len();
            if self.bytes > CLAUDE_OUTPUT_LINE_MAX_BYTES {
                return Err(invalid());
            }
            self.pending.insert(rank, (entry, text.to_owned()));
            return Ok(());
        }
        self.next += 1;
        if visit(entry, text)? {
            while let Some((entry, text)) = self.pending.remove(&self.next) {
                self.next += 1;
                self.bytes -= text.len();
                if !visit(entry, &text)? {
                    break;
                }
            }
        }
        Ok(())
    }
}
