//! Check each subagent's own session and agent IDs against the recorded spawn.
//! Metadata is optional. A compacted transcript may have lost its original call.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use sidekicks_provider::driver::import::transfer::MAX_NATIVE_FILES;

use super::{Record, invalid};
use crate::hooks::registration::CLAUDE_HELPER_TOOL_NAME;

#[derive(Default)]
pub(super) struct Lineage {
    helpers: BTreeMap<String, Helper>,
    calls: BTreeMap<String, Option<String>>,
    answers: BTreeMap<String, String>,
    compacted: BTreeSet<Option<String>>,
}

#[derive(Default)]
struct Helper {
    stem: String,
    metadata: Option<Metadata>,
    identified: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    agent_id: Option<String>,
    session_id: Option<String>,
    #[serde(rename = "parentAgentId")]
    parent: Option<String>,
    tool_use_id: Option<String>,
}

impl Lineage {
    pub(super) fn boundary(&mut self, kind: &Record) {
        self.compacted.insert(match kind {
            Record::Helper(agent) => Some(agent.as_str().to_owned()),
            Record::Lead | Record::Metadata(_) | Record::Result => None,
        });
    }

    pub(super) fn transcript(&mut self, key: &str, agent: &str) -> io::Result<()> {
        let helper = Helper {
            stem: key.strip_suffix(".jsonl").ok_or_else(invalid)?.to_owned(),
            ..Helper::default()
        };
        if self.helpers.insert(agent.to_owned(), helper).is_some() {
            return Err(invalid());
        }
        Ok(())
    }

    // The inventory is sorted, so the transcript must precede its own .meta.json.
    pub(super) fn metadata(
        &mut self,
        key: &str,
        agent: &str,
        source: &str,
        object: &Value,
    ) -> io::Result<()> {
        let helper = self.helpers.get_mut(agent).ok_or_else(invalid)?;
        let metadata = Metadata::deserialize(object)?;
        if helper.metadata.is_some()
            || key.strip_suffix(".meta.json") != Some(helper.stem.as_str())
            || metadata.agent_id.as_deref().is_some_and(|id| id != agent)
            || metadata
                .session_id
                .as_deref()
                .is_some_and(|id| id != source)
        {
            return Err(invalid());
        }
        helper.metadata = Some(metadata);
        Ok(())
    }

    pub(super) fn message(
        &mut self,
        kind: &Record,
        role: &str,
        row: &BTreeMap<String, Box<RawValue>>,
    ) -> io::Result<()> {
        let owner = match kind {
            Record::Helper(agent) => {
                let id = agent.as_str();
                if row.contains_key("agentId") {
                    self.helpers.get_mut(id).ok_or_else(invalid)?.identified = true;
                }
                Some(id)
            }
            Record::Lead => None,
            Record::Metadata(_) | Record::Result => return Err(invalid()),
        };
        let message: Value = serde_json::from_str(row.get("message").ok_or_else(invalid)?.get())?;
        if message["role"] != role {
            return Err(invalid());
        }
        let content = &message["content"];
        if content.is_string() {
            return Ok(());
        }
        let blocks = content.as_array().ok_or_else(invalid)?;
        for block in blocks {
            let tag = block["type"].as_str().ok_or_else(invalid)?;
            if tag == "tool_use"
                && role == "assistant"
                && matches!(
                    block["name"].as_str(),
                    Some(CLAUDE_HELPER_TOOL_NAME | "Task")
                )
            {
                let call = call_id(&block["id"])?;
                if self.calls.len() >= MAX_NATIVE_FILES
                    || self
                        .calls
                        .insert(call, owner.map(str::to_owned))
                        .is_some_and(|parent| parent.as_deref() != owner)
                {
                    return Err(invalid());
                }
            }
        }
        if role == "user"
            && let Some(result) = row.get("toolUseResult")
        {
            let result: Value = serde_json::from_str(result.get())?;
            if matches!(
                result["status"].as_str(),
                Some("completed" | "async_launched")
            ) && let Some(id) = result["agentId"].as_str()
            {
                let mut results = blocks.iter().filter(|block| block["type"] == "tool_result");
                let call = call_id(&results.next().ok_or_else(invalid)?["tool_use_id"])?;
                if !self.calls.contains_key(&call)
                    && self.calls.len() < MAX_NATIVE_FILES
                    && self.compacted.contains(&owner.map(str::to_owned))
                {
                    self.calls.insert(call.clone(), owner.map(str::to_owned));
                }
                if id.is_empty()
                    || id.len() > 128
                    || results.next().is_some()
                    || self.calls.get(&call).map(Option::as_deref) != Some(owner)
                    || self
                        .answers
                        .insert(call, id.to_owned())
                        .is_some_and(|old| old != id)
                {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }

    pub(super) fn verify(self) -> io::Result<()> {
        let mut answered = BTreeMap::new();
        for (call, agent) in &self.answers {
            answered.entry(agent).or_insert(call);
        }
        let mut parents = BTreeMap::new();
        let mut claimed = BTreeSet::new();
        for (agent, helper) in &self.helpers {
            let meta = helper.metadata.as_ref();
            let expected = meta.and_then(|m| m.parent.as_ref());
            let call = meta
                .and_then(|m| m.tool_use_id.as_ref())
                .or_else(|| answered.get(agent).copied());
            let Some(call) = call else {
                // Older SDK records may have neither optional sidecar ID. Only
                // the transcript's own matching agent and session can vouch for it.
                if !helper.identified {
                    return Err(invalid());
                }
                parents.insert(agent, expected);
                continue;
            };
            let child = self.answers.get(call);
            if !claimed.insert(call)
                || child.is_some_and(|id| id != agent)
                || (!helper.identified && child.is_none())
            {
                return Err(invalid());
            }
            let parent = match self.calls.get(call) {
                Some(parent) if expected.is_none() || expected == parent.as_ref() => {
                    parent.as_ref()
                }
                None if self.compacted.contains(&expected.cloned()) => expected,
                _ => return Err(invalid()),
            };
            parents.insert(agent, parent);
        }
        // Resolve every link to the lead once, rejecting cycles and unknown parents.
        let mut resolved = BTreeSet::<&String>::new();
        for agent in self.helpers.keys() {
            let mut path = Vec::new();
            let mut next = Some(agent);
            while let Some(id) = next {
                if resolved.contains(id) {
                    break;
                }
                path.push(id);
                next = parents.remove(id).ok_or_else(invalid)?;
            }
            resolved.extend(path);
        }
        Ok(())
    }
}

fn call_id(value: &Value) -> io::Result<String> {
    value
        .as_str()
        .filter(|id| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        })
        .map(str::to_owned)
        .ok_or_else(invalid)
}
