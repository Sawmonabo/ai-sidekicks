//! Thread references in collaboration events and paired native agent calls.
//! Prompt, turn and tool call IDs remain stable. Never search and replace user prose.

use std::collections::{BTreeMap, HashSet};
use std::io;

use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use super::invalid;

#[derive(Default)]
pub(super) struct References<'a> {
    names: Option<&'a BTreeMap<String, String>>,
    calls: HashSet<String>,
}

#[derive(Deserialize)]
struct Kind<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

impl<'a> References<'a> {
    pub(super) fn new(names: &'a BTreeMap<String, String>) -> Self {
        Self {
            names: Some(names),
            calls: HashSet::new(),
        }
    }

    pub(super) fn event(&self, raw: &mut Box<RawValue>, working: Option<&str>) -> io::Result<()> {
        let tag: Kind<'_> = serde_json::from_str(raw.get())?;
        if tag.kind == "thread_settings_applied" {
            let mut event: Value = serde_json::from_str(raw.get())?;
            self.fields(&mut event)?;
            let settings = &event["thread_settings"];
            // The thread identity is Codex's fork boundary. No source permissions,
            // workspace grants, instructions or plugin selections travel with it.
            let model = settings["model"].as_str().ok_or_else(invalid)?;
            let provider = settings["model_provider_id"].as_str().ok_or_else(invalid)?;
            let mut marker = json!({
                "type": tag.kind, "thread_id": event["thread_id"],
                "thread_settings": {"model": model, "model_provider_id": provider}
            });
            if let Some(working) = working {
                marker["thread_settings"] = json!({
                    "model": model, "model_provider_id": provider, "cwd": working,
                    "approval_policy": "never", "approvals_reviewer": "user",
                    "permission_profile": {
                        "type":"managed", "network":"restricted",
                        "file_system": {"type":"restricted", "entries":[]}
                    },
                    "collaboration_mode": {"mode":"default", "settings":{"model":model}}
                });
            }
            // The Guardian recorder recovers the last owned limits from the
            // settings event even when a checkpoint also carries those limits.
            if let Some(retention) = settings["guardian_retention"].as_object() {
                let mut limits = serde_json::Map::new();
                for key in ["assistant_record_bytes", "user_record_bytes"] {
                    if let Some(value) = retention.get(key).filter(|value| !value.is_null()) {
                        limits.insert(key.to_owned(), json!(value.as_u64().ok_or_else(invalid)?));
                    }
                }
                marker["thread_settings"]["guardian_retention"] = Value::Object(limits);
            }
            *raw = serde_json::value::to_raw_value(&marker)?;
            return Ok(());
        }
        let Some(names) = self.names else {
            return Ok(());
        };
        let mut event: Value = serde_json::from_str(raw.get())?;
        // A recorded successful spawn by this family needs its own captured
        // history. Earlier spawns inherited from a different fork remain historical.
        for owner in [&event, &event["item"]] {
            if owner["sender_thread_id"]
                .as_str()
                .is_some_and(|id| names.contains_key(id))
            {
                if owner["new_thread_id"]
                    .as_str()
                    .is_some_and(|id| !names.contains_key(id))
                {
                    return Err(invalid());
                }
                if owner["tool"] == "spawn_agent"
                    && owner["status"] == "completed"
                    && owner["receiver_thread_ids"].as_array().is_some_and(|ids| {
                        ids.iter()
                            .any(|id| id.as_str().is_none_or(|id| !names.contains_key(id)))
                    })
                {
                    return Err(invalid());
                }
            }
        }
        let mut changed = self.fields(&mut event)?;
        if tag.kind == "thread_goal_updated"
            && let Some(goal) = event.get_mut("goal")
        {
            changed |= self.fields(goal)?;
        }
        if let Some(item) = event.get_mut("item") {
            changed |= self.fields(item)?;
        }
        if changed {
            *raw = serde_json::value::to_raw_value(&event)?;
        }
        Ok(())
    }

    pub(super) fn response(&mut self, raw: &mut Box<RawValue>) -> io::Result<()> {
        let tag: Kind<'_> = serde_json::from_str(raw.get())?;
        if self.names.is_none() || !matches!(tag.kind, "function_call" | "function_call_output") {
            return Ok(());
        }
        let mut item: Value = serde_json::from_str(raw.get())?;
        let id = item["call_id"].as_str().ok_or_else(invalid)?;
        let changed = if tag.kind == "function_call" {
            if !matches!(
                item["name"].as_str(),
                Some(
                    "spawn_agent"
                        | "wait"
                        | "wait_agent"
                        | "close_agent"
                        | "resume_agent"
                        | "send_input"
                        | "interrupt_agent"
                        | "send_message"
                        | "followup_task"
                        | "list_agents"
                )
            ) {
                return Ok(());
            }
            if self.calls.len() >= 65_536 || id.len() > 512 {
                return Err(invalid());
            }
            self.calls.insert(id.to_owned());
            self.arguments(&mut item["arguments"])?
        } else if self.calls.remove(id) {
            let output = &mut item["output"];
            if let Some(parts) = output.as_array_mut() {
                let mut changed = false;
                for part in parts {
                    if let Some(text) = part.get_mut("text") {
                        changed |= self.arguments(text)?;
                    }
                }
                changed
            } else {
                self.arguments(output)?
            }
        } else {
            false
        };
        if changed {
            *raw = serde_json::value::to_raw_value(&item)?;
        }
        Ok(())
    }

    fn arguments(&self, text: &mut Value) -> io::Result<bool> {
        let Some(body) = text.as_str() else {
            return Ok(false);
        };
        // Native calls can also contain a failed invocation or a plain diagnostic.
        let Ok(mut data) = serde_json::from_str::<Value>(body) else {
            return Ok(false);
        };
        let mut changed = self.fields(&mut data)?;
        for key in ["id", "ids", "agent_id", "target"] {
            if let Some(value) = data.get_mut(key) {
                changed |= self.reference(value);
            }
        }
        if changed {
            *text = Value::String(serde_json::to_string(&data)?);
        }
        Ok(changed)
    }

    fn fields(&self, data: &mut Value) -> io::Result<bool> {
        let mut changed = false;
        for key in [
            "thread_id",
            "sender_thread_id",
            "new_thread_id",
            "receiver_thread_id",
            "agent_thread_id",
            "receiver_thread_ids",
            "threadId",
            "senderThreadId",
            "newThreadId",
            "receiverThreadId",
            "receiverThreadIds",
            "agentThreadId",
        ] {
            if let Some(value) = data.get_mut(key) {
                changed |= self.reference(value);
            }
        }
        for key in [
            "agents",
            "receiver_agents",
            "agent_statuses",
            "receiverAgents",
            "agentStatuses",
        ] {
            if let Some(records) = data.get_mut(key).and_then(Value::as_array_mut) {
                for record in records {
                    for field in ["thread_id", "threadId", "agent_id"] {
                        if let Some(id) = record.get_mut(field) {
                            changed |= self.reference(id);
                        }
                    }
                }
            }
        }
        if let Some(names) = self.names {
            for key in ["statuses", "status", "agents_states", "agentsStates"] {
                if let Some(statuses) = data.get_mut(key).and_then(Value::as_object_mut) {
                    let keys = statuses
                        .keys()
                        .filter(|id| names.contains_key(*id))
                        .cloned()
                        .collect::<Vec<_>>();
                    for id in keys {
                        let status = statuses.remove(&id).ok_or_else(invalid)?;
                        if statuses.insert(names[&id].clone(), status).is_some() {
                            return Err(invalid());
                        }
                        changed = true;
                    }
                }
            }
        }
        Ok(changed)
    }

    pub(super) fn reference(&self, value: &mut Value) -> bool {
        if let Some(values) = value.as_array_mut() {
            let mut changed = false;
            for item in values {
                changed |= self.reference(item);
            }
            return changed;
        }
        if let Some(id) = value.as_str().and_then(|id| self.names?.get(id)) {
            *value = Value::String(id.clone());
            true
        } else {
            false
        }
    }
}
