//! Historical observations are evidence about a conversation, not live deliveries.
//! Match each helper to its launch on the sender's run, independently of tool order.

use std::collections::{HashMap, HashSet};

use serde_json::value::to_raw_value;
use serde_json::{Map, Value};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::usage::SessionContextCompactedPayload;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_contracts::run::subagent::{SubagentId, SubagentLifecyclePayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::transfer::MAX_NATIVE_FILES;
use sidekicks_provider::driver::record_reading::{
    RecordedActivity, RecordedHelper, ReorderItemId, recorded_row,
};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::{compaction_occurrence, internal, recorded_time};
use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, CONTEXT_COMPACTION_ITEM_TYPE, SUB_AGENT_ACTIVITY_ITEM_TYPE,
};
use crate::delivery::children::CodexHelperSettings;
use crate::delivery::children::activity::helper_endings;
use crate::delivery::rows::{CodexRowRun, item_type, recorded_interaction};
use crate::service::supervisor::routing::{CodexMultiAgentVersion, read_spawned_helpers};
use crate::session::history::import::children::Children;
use crate::thread::view::request_thread_reading;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

/// Observations on a single thread. A restored helper is never registered here.
pub(in crate::session::history) struct Activity<'a> {
    connection: &'a CodexAppServerConnection,
    thread: &'a str,
    observed: Option<&'a RecordedActivity>,
    children: Option<&'a mut Children>,
    root: Option<&'a str>,
    launched: HashSet<String>,
    active: HashMap<String, SubagentLifecyclePayload>,
    turn: String,
    boundaries: HashSet<String>,
    receipts: HashSet<String>,
}

/// One historical event and the provider identity used to recognize it on replay.
pub(in crate::session::history) struct Observation {
    /// Native occurrence scoped to its carrying run.
    pub(in crate::session::history) key: ReorderItemId,
    /// Passive event in the provider’s own order.
    pub(in crate::session::history) row: SessionEventDraft,
}

impl Observation {
    fn new(
        key: ReorderItemId,
        row: LateAppendableRow,
        item: &Map<String, Value>,
    ) -> Result<Self, DriverError> {
        let mut row = recorded_row(row, None).map_err(internal)?;
        if let Some(at) =
            recorded_time(item, "completedAtMs").or_else(|| recorded_time(item, "startedAtMs"))
        {
            row = row.with_occurred_at(at);
        }
        Ok(Self { key, row })
    }
}

impl<'a> Activity<'a> {
    /// Observe one sender on the same native connection.
    pub(in crate::session::history) fn new(
        connection: &'a CodexAppServerConnection,
        thread: &'a str,
        observed: Option<&'a RecordedActivity>,
    ) -> Self {
        Self {
            connection,
            thread,
            observed,
            children: None,
            root: None,
            launched: HashSet::new(),
            active: HashMap::new(),
            turn: String::new(),
            boundaries: HashSet::new(),
            receipts: HashSet::new(),
        }
    }

    /// Only an independent import reads child bodies.
    pub(in crate::session::history) fn descendants(
        &mut self,
        children: &'a mut Children,
        root: Option<&'a str>,
    ) {
        self.children = Some(children);
        self.root = root;
    }

    /// Reset ordinals for each physical turn, preserving pending helpers.
    pub(in crate::session::history) fn begin_turn(&mut self, turn: &str) {
        turn.clone_into(&mut self.turn);
        self.boundaries.clear();
    }

    fn compaction(
        &mut self,
        item: &Map<String, Value>,
        session_id: SessionId,
        run: RunId,
    ) -> Result<Vec<Observation>, DriverError> {
        let Some(id) = read_non_empty_string(item, "id") else {
            return Ok(Vec::new());
        };
        let index = self.boundaries.len();
        if self.turn.is_empty() || !self.boundaries.insert(id.to_owned()) {
            return Ok(Vec::new());
        }
        let occurrence = compaction_occurrence(&self.turn, index);
        if self
            .observed
            .is_some_and(|seen| seen.compactions.contains_key(occurrence.as_str()))
        {
            return Ok(Vec::new());
        }
        let key = ReorderItemId::new(run, occurrence.as_str());
        let row = LateAppendableRow::SessionContextCompacted(SessionContextCompactedPayload {
            session_id,
            run_id: Some(run),
            provider: DESCRIPTOR.provider_id(),
            provider_occurrence: Some(occurrence),
            trigger: None,
            duration_ms: None,
            pre_compaction_tokens: None,
            post_compaction_tokens: None,
            summary: None,
            source_epoch: None,
            source_position: None,
        });
        Ok(vec![Observation::new(key, row, item)?])
    }

    // A copied parent turn can still refer to the source's helper.
    async fn verified(&self, thread: &str) -> Result<bool, DriverError> {
        match request_thread_reading(self.connection, thread, CODEX_REQUEST_TIMEOUT).await {
            Ok(Some(child)) => Ok(child.id.as_deref() == Some(thread)
                && child.spawned_by.as_deref() == Some(self.thread)),
            Ok(None) => Ok(false),
            Err(error) if error.is_absent_thread(thread) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    // Only the native completion naming a distinct, terminal child turn
    // upgrades an interaction receipt to an inspectable historical invocation.
    async fn followup(
        &mut self,
        carrier: &CodexRowRun,
        item: &Map<String, Value>,
        thread: &str,
        call: &ToolCallId,
    ) -> Result<Option<Observation>, DriverError> {
        if self.active.contains_key(thread)
            || thread == self.thread
            || !self
                .children
                .as_deref()
                .is_some_and(|children| children.has_completion(thread, call.as_str()))
            || !self.verified(thread).await?
        {
            return Ok(None);
        }
        let Ok(subagent_id) = SubagentId::new(thread.to_owned()) else {
            return Ok(None);
        };
        let mut payload = SubagentLifecyclePayload {
            session_id: carrier.session_id,
            run_id: carrier.run_id,
            provider: DESCRIPTOR.provider_id(),
            subagent_id,
            child_run_id: None,
            parent_tool_call_id: Some(call.clone()),
            is_launch: false,
            task: None,
            source_epoch: None,
            source_position: None,
        };
        let Some(children) = self.children.as_deref_mut() else {
            return Ok(None);
        };
        let Some(id) = children
            .queue(
                self.connection,
                &payload,
                None,
                &self.turn,
                self.root.unwrap_or(&self.turn),
            )
            .await?
        else {
            return Ok(None);
        };
        payload.child_run_id = Some(id);
        self.active.insert(thread.to_owned(), payload.clone());
        Observation::new(
            ReorderItemId::new(carrier.run_id, call.as_str()),
            LateAppendableRow::AgentSubagentStarted(payload),
            item,
        )
        .map(Some)
    }

    /// Read verified observations, failing on unreadable native evidence.
    pub(in crate::session::history) async fn read(
        &mut self,
        item: &Map<String, Value>,
        carrier: &CodexRowRun,
    ) -> Result<Vec<Observation>, DriverError> {
        let run = carrier.run_id;
        let session_id = carrier.session_id;
        match item_type(item) {
            Some(CONTEXT_COMPACTION_ITEM_TYPE) => return self.compaction(item, session_id, run),
            Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE)
                if read_non_empty_string(item, "senderThreadId") == Some(self.thread) => {}
            Some(SUB_AGENT_ACTIVITY_ITEM_TYPE)
                if read_non_empty_string(item, "senderThreadId")
                    .is_none_or(|id| id == self.thread) =>
            {
                if let Some((payload, path)) = recorded_interaction(item, carrier, self.thread)
                    && let Some(id) = payload.tool_call_id.as_ref()
                {
                    let key = ReorderItemId::new(run, id.as_str());
                    if self.observed.is_some_and(|seen| {
                        seen.completed.contains(&(
                            payload.tool_name.as_str().to_owned(),
                            key.provider_id.clone(),
                        ))
                    }) || !self.receipts.insert(key.provider_id.clone())
                    {
                        return Ok(Vec::new());
                    }
                    if let Some(thread) = read_non_empty_string(item, "agentThreadId") {
                        if self.observed.is_some_and(|seen| {
                            seen.helpers.contains_key(&(
                                SessionEventType::AgentSubagentStarted,
                                thread.to_owned(),
                                key.provider_id.clone(),
                            ))
                        }) {
                            return Ok(Vec::new());
                        }
                        if let Some(start) = self.followup(carrier, item, thread, id).await? {
                            return Ok(vec![start]);
                        }
                    }
                    let mut event = Observation::new(
                        key,
                        LateAppendableRow::AgentToolCallCompleted(payload),
                        item,
                    )?;
                    event.row = event.row.with_content_body(path);
                    return Ok(vec![event]);
                }
            }
            _ => return Ok(Vec::new()),
        }
        let mut rows = Vec::new();
        let completed = read_non_empty_string(item, "status") == Some("completed");
        let raw = to_raw_value(item).map_err(internal)?;
        for helper in read_spawned_helpers(completed, &raw) {
            let id = helper.thread_id;
            let Some(call) = helper.call_id.and_then(|id| ToolCallId::new(id).ok()) else {
                continue;
            };
            let Ok(subagent_id) = SubagentId::new(id.clone()) else {
                continue;
            };
            if id == self.thread
                || self.launched.len() >= MAX_NATIVE_FILES
                || !self.launched.insert(id.clone())
            {
                continue;
            }
            let existing = self.observed.and_then(|seen| {
                seen.helpers.get(&(
                    SessionEventType::AgentSubagentStarted,
                    id.clone(),
                    call.as_str().to_owned(),
                ))
            });
            let owner = match existing {
                Some(RecordedHelper::Passive(owner)) => *owner,
                None if self.verified(&id).await? => run,
                Some(RecordedHelper::Admitted) | None => continue,
            };
            let key = ReorderItemId::new(owner, call.as_str());
            let mut payload = SubagentLifecyclePayload {
                session_id,
                run_id: owner,
                provider: DESCRIPTOR.provider_id(),
                subagent_id,
                child_run_id: None,
                parent_tool_call_id: Some(call),
                is_launch: true,
                task: None,
                source_epoch: None,
                source_position: None,
            };
            if let Some(children) = self.children.as_deref_mut() {
                let settings = CodexHelperSettings::default()
                    .launched(
                        helper.model,
                        helper.reasoning_effort,
                        helper.multi_agent_version,
                    )
                    .into_run_settings();
                payload.child_run_id = children
                    .queue(
                        self.connection,
                        &payload,
                        (settings.model_id.is_some() || settings.effort.is_some())
                            .then_some(settings),
                        &self.turn,
                        self.root.unwrap_or(&self.turn),
                    )
                    .await?;
            }
            self.active.insert(
                id,
                SubagentLifecyclePayload {
                    is_launch: false,
                    ..payload.clone()
                },
            );
            if existing.is_none() {
                if helper.multi_agent_version == CodexMultiAgentVersion::V2 {
                    payload.task = helper.ask.and_then(|text| MessageContent::new(text).ok());
                }
                rows.push(Observation::new(
                    key,
                    LateAppendableRow::AgentSubagentStarted(payload),
                    item,
                )?);
            }
        }
        for end in helper_endings(item) {
            if end.status == "notFound" {
                continue;
            }
            let Some(payload) = self.active.remove(end.thread) else {
                continue;
            };
            let Some(call) = payload.parent_tool_call_id.as_ref() else {
                continue;
            };
            if self.observed.is_some_and(|seen| {
                seen.helpers.contains_key(&(
                    SessionEventType::AgentSubagentCompleted,
                    end.thread.to_owned(),
                    call.as_str().to_owned(),
                ))
            }) {
                continue;
            }
            let key = ReorderItemId::new(payload.run_id, call.as_str());
            rows.push(Observation::new(
                key,
                LateAppendableRow::AgentSubagentCompleted(payload),
                item,
            )?);
        }
        Ok(rows)
    }
}
