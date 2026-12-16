use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::{AgentTreeMember, ChildHandle};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::orchestration::{
    AgentChildRunLinkListResponse, ChildRunHead, ChildRunLink,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::cost::AgentSpend;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::instant;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_run_id, test_session_id};
use sidekicks_store::events::session::read::session_read_bound;

use super::{AgentTreeReadError, ResolvedChild, read_agent_tree, resolve_child};
use crate::agent_tree::store::{NewAgentTreeNode, bind_newest_run, insert_node, mint_child_handle};
use crate::agents::projection::test_fixture::{
    binding, project, run_statements, session_created, write_log_row,
};

/// The provider that names every helper of these tests, in its started rows and its nodes alike.
pub(crate) const HELPER_PROVIDER: &str = "test-provider";

/// The instant `second` seconds into the tests' minute, so rows written in order also start in
/// order.
pub(crate) fn at(second: u32) -> String {
    format!("2026-10-28T09:00:{second:02}.000Z")
}

/// A fresh agent id.
pub(crate) fn agent_id() -> AgentId {
    AgentId::new(&mint_uuid_v7().to_string()).expect("a minted UUID is an agent id")
}

/// What a test node's first start named, each `None` where it named nothing.
#[derive(Default)]
pub(crate) struct NodeStart<'start> {
    /// The name its provider gave it.
    pub(crate) name: Option<&'start str>,
    /// The role it started in.
    pub(crate) role: Option<&'start str>,
    /// The ask it was started with.
    pub(crate) ask: Option<&'start str>,
    /// The model its start named.
    pub(crate) model_id: Option<&'start str>,
    /// The effort its start named.
    pub(crate) effort: Option<&'start str>,
}

/// One session's runs, nodes and log, on a database holding the agent tree's and the agents'
/// tables, with a lead agent whose `agents` row runs on `model-lead` at `medium`.
pub(crate) struct SessionLog {
    /// The database, which a test may open the event log on.
    pub(crate) database: TestDatabase,
    /// The connection every row is written and read through.
    pub(crate) connection: Connection,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The sequence the next row of the log takes.
    pub(crate) sequence: i64,
    /// The session's lead agent.
    pub(crate) lead: AgentId,
}

impl SessionLog {
    /// A fresh session with its lead.
    pub(crate) fn new() -> Self {
        let database = TestDatabase::new(
            crate::agent_tree::schema::schema_parts()
                .with_parts(crate::agents::schema::schema_parts())
                .with_parts(crate::budget::schema::schema_parts()),
        );
        let connection = database.opener()().expect("the test opens its database");
        let session_id = test_session_id();
        let lead = agent_id();
        let mut lead_binding = binding(STAND_IN_PROVIDERS[0].id, "model-lead");
        lead_binding["effort"] = json!("medium");
        project(
            &connection,
            session_id,
            &session_created(session_id, lead.text().as_str(), &lead_binding),
        );
        Self {
            database,
            connection,
            session_id,
            sequence: 0,
            lead,
        }
    }

    /// Writes one row of the log at `occurred_at`, filed under `run_id` where it names one, and
    /// answers its sequence.
    pub(crate) fn event(
        &mut self,
        event_type: SessionEventType,
        payload: &Value,
        run_id: Option<RunId>,
        occurred_at: &str,
    ) -> i64 {
        let sequence = self.sequence;
        write_log_row(
            &self.connection,
            self.session_id,
            sequence,
            (event_type, payload),
            run_id,
            occurred_at,
        );
        self.sequence += 1;
        sequence
    }

    /// A run in `state` for `agent_id`, under `parent` reached as it names, queued at `queued_at`.
    pub(crate) fn run(
        &mut self,
        parent: Option<(RunId, ChildRunProvenance)>,
        state: RunState,
        agent_id: AgentId,
        queued_at: &str,
    ) -> RunId {
        let run_id = test_run_id();
        self.connection
            .execute(
                "INSERT INTO runs (run_id, session_id, parent_run_id, reached_by, state,
                                   run_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                params![
                    run_id.text().as_str(),
                    self.session_id.text().as_str(),
                    parent.map(|(parent_run_id, _)| parent_run_id.text().as_str().to_owned()),
                    parent.map(|(_, reached_by)| <&'static str>::from(reached_by)),
                    <&'static str>::from(state),
                ],
            )
            .expect("the test writes the run");
        self.event(
            SessionEventType::AgentRunQueued,
            &json!({ "agentId": agent_id }),
            Some(run_id),
            queued_at,
        );
        run_id
    }

    /// A helper's own run under `parent_run_id`, for the lead's agent as a provider subagent's is,
    /// with the helper start that names it.
    pub(crate) fn own_run(
        &mut self,
        parent_run_id: RunId,
        subagent_id: &str,
        state: RunState,
        queued_at: &str,
    ) -> RunId {
        let run_id = self.run(
            Some((parent_run_id, ChildRunProvenance::ProviderSubagent)),
            state,
            self.lead,
            queued_at,
        );
        self.event(
            SessionEventType::AgentSubagentStarted,
            &json!({
                "sessionId": self.session_id,
                "runId": parent_run_id,
                "provider": HELPER_PROVIDER,
                "subagentId": subagent_id,
                "childRunId": run_id,
            }),
            Some(parent_run_id),
            queued_at,
        );
        run_id
    }

    /// A node whose first start named no model or effort.
    pub(crate) fn node(
        &self,
        own_run_id: RunId,
        subagent_id: &str,
        parent_child_handle: Option<&ChildHandle>,
        started_at: &str,
    ) -> ChildHandle {
        self.node_on(
            own_run_id,
            subagent_id,
            parent_child_handle,
            started_at,
            &NodeStart::default(),
        )
    }

    /// The one place a test builds and writes a node, its first start naming what `start` names.
    pub(crate) fn node_on(
        &self,
        own_run_id: RunId,
        subagent_id: &str,
        parent_child_handle: Option<&ChildHandle>,
        started_at: &str,
        start: &NodeStart<'_>,
    ) -> ChildHandle {
        let handle = mint_child_handle();
        let statement = insert_node(&NewAgentTreeNode {
            child_handle: handle.clone(),
            session_id: self.session_id,
            provider_name: ProviderId::new(HELPER_PROVIDER.to_owned()).expect("a provider id"),
            subagent_id: subagent_id.to_owned(),
            parent_subagent_id: None,
            parent_child_handle: parent_child_handle.cloned(),
            name: start.name.map(str::to_owned),
            role: start.role.map(str::to_owned),
            provider_path: None,
            ask: start.ask.map(str::to_owned),
            model_id: start.model_id.map(str::to_owned),
            effort: start.effort.map(str::to_owned),
            start_call_id: None,
            own_run_id,
            started_at: instant(started_at),
        });
        run_statements(&self.connection, &[statement]);
        handle
    }

    /// Binds the node `handle` to its newest own run `own_run_id`.
    pub(crate) fn bind(&self, handle: &ChildHandle, own_run_id: RunId, updated_at: &str) {
        let updated_at = instant(updated_at);
        run_statements(
            &self.connection,
            &[bind_newest_run(handle, own_run_id, None, &updated_at)],
        );
    }

    fn read_before(
        &self,
        before_sequence: Option<i64>,
        agent_spend: &[AgentSpend],
    ) -> AgentChildRunLinkListResponse {
        let read_bound = session_read_bound(|_| None, &self.session_id, before_sequence);
        read_agent_tree(&self.connection, &self.session_id, read_bound, agent_spend)
            .expect("the tree reads")
    }

    /// The whole tree, every row of the log read.
    pub(crate) fn read(&self) -> AgentChildRunLinkListResponse {
        self.read_before(None, &[])
    }
}

/// The head of `link`.
pub(crate) fn head(link: &ChildRunLink) -> &ChildRunHead {
    match link {
        ChildRunLink::Run { head, .. } | ChildRunLink::ProviderChild { head, .. } => head,
    }
}

/// The link a helper's handle names.
pub(crate) fn helper_link<'tree>(
    tree: &'tree AgentChildRunLinkListResponse,
    handle: &ChildHandle,
) -> &'tree ChildRunLink {
    tree.children
        .iter()
        .find(|link| {
            matches!(link, ChildRunLink::ProviderChild { child_handle, .. }
                if child_handle == handle)
        })
        .expect("the helper is listed")
}

/// The link of the run `run_id`.
pub(crate) fn run_link(tree: &AgentChildRunLinkListResponse, run_id: RunId) -> &ChildRunLink {
    tree.children
        .iter()
        .find(|link| {
            matches!(link, ChildRunLink::Run { child_run_id, .. } if *child_run_id == run_id)
        })
        .expect("the run is listed")
}

// T starts P, P starts N, then P's message resumes T under P's run, and a bridged run B2 hangs
// under T's first own run. Killed by the skip of a node already in the ancestry (a member
// repeats), by the skip of the child itself, and by runs mapped to their node by its newest own
// run alone (B2 then reads only the lead).
#[test]
fn crossing_node_and_run_chains_end_without_repeating_a_member() {
    let mut session = SessionLog::new();
    let lead = session.lead;
    let lead_run = session.run(None, RunState::Running, lead, &at(0));
    let first_run_of_t = session.own_run(lead_run, "t", RunState::Completed, &at(1));
    let t = session.node(first_run_of_t, "t", None, &at(1));
    let run_of_p = session.own_run(first_run_of_t, "p", RunState::Running, &at(2));
    let p = session.node(run_of_p, "p", Some(&t), &at(2));
    let run_of_n = session.own_run(run_of_p, "n", RunState::Running, &at(3));
    let n = session.node(run_of_n, "n", Some(&p), &at(3));
    let resumed_run_of_t = session.own_run(run_of_p, "t", RunState::Running, &at(4));
    session.bind(&t, resumed_run_of_t, &at(4));
    let bridged = session.run(
        Some((first_run_of_t, ChildRunProvenance::BridgeRun)),
        RunState::Running,
        lead,
        &at(5),
    );

    let tree = session.read();
    let member_t = helper_member(run_of_p, &t);
    let member_p = helper_member(first_run_of_t, &p);
    assert_eq!(
        ancestry(helper_link(&tree, &n)),
        [agent_member(lead), member_t.clone(), member_p.clone()]
    );
    assert_eq!(
        ancestry(helper_link(&tree, &t)),
        [agent_member(lead), member_p]
    );
    assert_eq!(
        ancestry(helper_link(&tree, &p)),
        [agent_member(lead), member_t.clone()]
    );
    assert_eq!(
        ancestry(run_link(&tree, bridged)),
        [agent_member(lead), member_t]
    );
}

// Three helpers whose calls asked `high`: the first's own run reported `medium`, the second made no
// tool call and reported nothing, the third's model works at no effort level and reported none.
// Half of the agent tree's effort test: killed by the call's asked effort kept over the report, by
// a report read from the wrong run (the second then reading `medium`), and by a report of none
// read as no report (the third then reading `high`).
#[test]
fn a_helpers_reported_effort_comes_before_the_effort_its_call_asked() {
    let mut session = SessionLog::new();
    let lead = session.lead;
    let lead_run = session.run(None, RunState::Running, lead, &at(0));
    let asked_high = NodeStart {
        effort: Some("high"),
        ..NodeStart::default()
    };
    let reporting_run = session.own_run(lead_run, "reporting", RunState::Running, &at(1));
    let reporting = session.node_on(reporting_run, "reporting", None, &at(1), &asked_high);
    let silent_run = session.own_run(lead_run, "silent", RunState::Running, &at(2));
    let silent = session.node_on(silent_run, "silent", None, &at(2), &asked_high);
    session.event(
        SessionEventType::AgentRunEffortReported,
        &json!({
            "sessionId": session.session_id,
            "runId": reporting_run,
            "runVersion": 1,
            "effort": "medium",
        }),
        Some(reporting_run),
        &at(3),
    );
    let levelless_run = session.own_run(lead_run, "levelless", RunState::Running, &at(4));
    let levelless = session.node_on(levelless_run, "levelless", None, &at(4), &asked_high);
    session.event(
        SessionEventType::AgentRunEffortReported,
        &json!({
            "sessionId": session.session_id,
            "runId": levelless_run,
            "runVersion": 1,
        }),
        Some(levelless_run),
        &at(5),
    );

    let tree = session.read();
    let effort_of = |handle: &ChildHandle| head(helper_link(&tree, handle)).effort.clone();
    assert_eq!(
        effort_of(&reporting)
            .as_ref()
            .map(sidekicks_contracts::wire::text::FreeFormText::as_str),
        Some("medium")
    );
    assert_eq!(
        effort_of(&silent)
            .as_ref()
            .map(sidekicks_contracts::wire::text::FreeFormText::as_str),
        Some("high")
    );
    assert_eq!(effort_of(&levelless), None);
}

// Killed by the session check dropped, by the node's first own run read instead of its newest, by
// a missing own run read as no child, by a held stop left unfolded (the held node reading
// `interrupted`), and by the fold taken where no helper stop names the own run (the unheld node
// reading `stopped`).
#[test]
fn a_handle_resolves_to_its_node_in_its_session_only() {
    let mut session = SessionLog::new();
    let lead = session.lead;
    let lead_run = session.run(None, RunState::Running, lead, &at(0));
    let other_lead_run = session.run(None, RunState::Running, lead, &at(1));
    let first_run = session.own_run(lead_run, "h", RunState::Completed, &at(2));
    let handle = session.node(first_run, "h", None, &at(2));
    let newest_run = session.own_run(other_lead_run, "h", RunState::WaitingForInput, &at(3));
    session.bind(&handle, newest_run, &at(3));
    let held_run = session.own_run(lead_run, "held", RunState::Interrupted, &at(4));
    let held = session.node(held_run, "held", None, &at(4));
    let unheld_run = session.own_run(lead_run, "unheld", RunState::Interrupted, &at(5));
    let unheld = session.node(unheld_run, "unheld", None, &at(5));
    let session_id = session.session_id;
    session.event(
        SessionEventType::AgentSubagentStopped,
        &json!({
            "sessionId": session_id,
            "runId": lead_run,
            "provider": HELPER_PROVIDER,
            "subagentId": "held",
            "childRunId": held_run,
        }),
        Some(lead_run),
        &at(6),
    );

    let resolve = |session_id: &SessionId, child_handle: &ChildHandle| {
        resolve_child(&session.connection, session_id, child_handle)
    };
    assert!(matches!(
        resolve(&session.session_id, &mint_child_handle()),
        Ok(None)
    ));
    assert!(matches!(resolve(&test_session_id(), &handle), Ok(None)));

    let resolved: ResolvedChild = resolve(&session.session_id, &handle)
        .expect("the handle resolves")
        .expect("the node is the session's");
    assert_eq!(resolved.node.own_run_id, newest_run);
    assert_eq!(resolved.state, RunState::WaitingForInput);
    assert_eq!(resolved.parent_run_id, other_lead_run);
    assert_eq!(resolved.member(), helper_member(other_lead_run, &handle));
    let state_of = |child_handle: &ChildHandle| {
        resolve(&session_id, child_handle)
            .expect("the handle resolves")
            .expect("the node is the session's")
            .state
    };
    assert_eq!(state_of(&held), RunState::Stopped);
    assert_eq!(state_of(&unheld), RunState::Interrupted);

    session
        .connection
        .execute(
            "DELETE FROM runs WHERE run_id = ?1",
            [newest_run.text().as_str()],
        )
        .expect("the test deletes the run");
    assert!(matches!(
        resolve(&session.session_id, &handle),
        Err(AgentTreeReadError::RunMissing { run_id }) if run_id == newest_run
    ));
}

// A helper its provider nicknamed (Codex's `Euler`, an `explorer`) and one it named only by its
// subagent type (Claude Code's `general-purpose`). Killed by the nickname read as the name, by the
// nickname dropped, and by a nickname made up where the provider gave none.
#[test]
fn a_helper_is_named_by_its_role_with_its_nickname_apart() {
    let mut session = SessionLog::new();
    let lead = session.lead;
    let lead_run = session.run(None, RunState::Running, lead, &at(0));
    let nicknamed_run = session.own_run(lead_run, "nicknamed", RunState::Running, &at(1));
    let nicknamed = session.node_on(
        nicknamed_run,
        "nicknamed",
        None,
        &at(1),
        &NodeStart {
            name: Some("Euler"),
            role: Some("explorer"),
            ..NodeStart::default()
        },
    );
    let typed_run = session.own_run(lead_run, "typed", RunState::Running, &at(2));
    let typed = session.node_on(
        typed_run,
        "typed",
        None,
        &at(2),
        &NodeStart {
            role: Some("general-purpose"),
            ..NodeStart::default()
        },
    );

    let tree = session.read();
    let names = |handle: &ChildHandle| {
        let link_head = head(helper_link(&tree, handle));
        (
            link_head
                .agent_name
                .as_ref()
                .map(|name| name.as_str().to_owned()),
            link_head
                .nickname
                .as_ref()
                .map(|nickname| nickname.as_str().to_owned()),
        )
    };
    assert_eq!(
        names(&nicknamed),
        (Some("explorer".to_owned()), Some("Euler".to_owned()))
    );
    assert_eq!(names(&typed), (Some("general-purpose".to_owned()), None));
}

fn ancestry(link: &ChildRunLink) -> Vec<AgentTreeMember> {
    head(link).ancestry.as_slice().to_vec()
}

fn agent_member(agent_id: AgentId) -> AgentTreeMember {
    AgentTreeMember::Agent { agent_id }
}

fn helper_member(run_id: RunId, handle: &ChildHandle) -> AgentTreeMember {
    AgentTreeMember::ProviderChild {
        run_id,
        child_handle: handle.clone(),
    }
}
