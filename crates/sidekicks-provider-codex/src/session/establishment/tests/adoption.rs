//! The adoption by handle the continuation tests drive: a lead run standing with its cut turn
//! open, the service's scripted answers to each resume, page, listing and turn start, and what the
//! adoption sent and answered; a loaded conversation's adoption once the daemon's tool servers
//! moved; and the daemon's entries a cold resume carries.

use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::run::events::TurnEndCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::callback_tools::host::test_host::completing_callback_tool_host;
use sidekicks_provider::driver::session_control::held_run_continue::HeldRunContinue;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, LiveRunResume, OpenTurnResume, ProviderTurnAnswer,
};
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::port::run_host::test_host::EngineCall;
use sidekicks_provider::port::tool_server_route::{ToolServerConversation, ToolServerRoute};
use sidekicks_provider::run::turn_end::TurnOutcome;
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, compose_test_resume_params, spawn_config_on, spawned_build,
    test_provider_account_id,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;

use super::EveryEntryRoute;
use crate::DESCRIPTOR;
use crate::service::supervisor::test_service::{
    listed_daemon_hook_rows, start_scripted_codex_service,
};
use crate::session::establishment::CodexEstablishedSession;
use crate::session::test_fixture::TestCodexSession;
use crate::session::test_fixture::messages::fork_reply;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::transport::connection::scripted_service::ScriptedService;

/// The conversation a resume by handle adopts, beside the test session's own.
pub(super) const ADOPTED_THREAD: &str = "thread-adopted";

/// A fresh conversation for the turn that continues an idle thread with a stale profile.
pub(super) const REFRESHED_THREAD: &str = "thread-refreshed";

/// The lead run's turn the end of its service cut.
pub(super) const CUT_TURN: &str = "turn-cut";

/// The first turn of the cut turn's chain.
pub(super) const ROOT_TURN: &str = "turn-root";

/// The turn Codex starts for the continuation.
pub(super) const CONTINUATION_TURN: &str = "turn-continued";

/// The first turn of a chain other than the cut turn's.
pub(super) const OTHER_ROOT_TURN: &str = "turn-other-root";

/// The cut turn's number within its run.
pub(super) const CUT_TURN_NUMBER: u64 = 2;

// What a resume by handle did: its result, the session it established, and each `thread/resume`,
// `turn/start` and `thread/unsubscribe` it sent.
pub(super) struct Adoption {
    pub(super) result: DriverResumeResult,
    pub(super) established: Option<Box<CodexEstablishedSession>>,
    pub(super) resumes: Vec<Value>,
    pub(super) turn_starts: Vec<Value>,
    pub(super) unsubscribes: Vec<Value>,
}

impl Adoption {
    // The answer for `run_id` the result gives.
    pub(super) fn answer_of(&self, run_id: RunId) -> ProviderTurnAnswer {
        let DriverResumeResult::Resumed { runs, .. } = &self.result else {
            panic!("the conversation is adopted: {:?}", self.result);
        };
        runs.iter()
            .find(|answer| answer.run_id == run_id)
            .map(|answer| answer.turn)
            .expect("the run is answered")
    }
}

// How the service answers an adoption: whether it holds the conversation loaded, until an
// unsubscribe unloads it where it is not active, as Codex unloads no conversation it runs, the
// status each resume reads it at, the turns of each resume's page in order (none past the list, or
// where an entry is `None`), the turns it lists, each `turn/start`'s answer (a refusal where it
// holds an error), left unanswered where it is `None`, and how it answers for each helper; and
// how the daemon's tool servers are reached, its hook rows listed trusted.
pub(super) struct AdoptionScript {
    pub(super) is_loaded: bool,
    pub(super) status: &'static str,
    pub(super) resume_pages: Vec<Option<Value>>,
    pub(super) listed_turns: Value,
    pub(super) turn_start_answer: Option<Value>,
    pub(super) helpers: Vec<HelperScript>,
    pub(super) route: RouteScript,
}

// Whether the daemon has a route and whether it recovered the previous address.
#[derive(Clone, Copy)]
pub(super) enum RouteScript {
    Unregistered,
    Moved,
    SamePort,
    Verified,
}

// How the service answers for one helper's conversation: whether it holds it loaded, its resume's
// page (a refusal where it holds an error), and the turns it lists, newest first. A helper no
// script names lists no turn.
pub(super) struct HelperScript {
    pub(super) thread_id: &'static str,
    pub(super) is_loaded: bool,
    pub(super) resume_page: Value,
    pub(super) listed_turns: Value,
}

impl AdoptionScript {
    // The conversation held unloaded and read idle with no page, its turns `listed_turns`, each
    // `turn/start` answered with `turn_start_answer`.
    pub(super) fn unloaded(listed_turns: Value, turn_start_answer: Value) -> Self {
        Self {
            is_loaded: false,
            status: "idle",
            resume_pages: Vec::new(),
            listed_turns,
            turn_start_answer: Some(turn_start_answer),
            helpers: Vec::new(),
            route: RouteScript::Unregistered,
        }
    }

    // The conversation held loaded and read active, its resume's page holding `newest_turn`, its
    // turns `listed_turns`, and no `turn/start` answered.
    pub(super) fn loaded_active(listed_turns: Value, newest_turn: Value) -> Self {
        Self {
            is_loaded: true,
            status: "active",
            resume_pages: vec![Some(Value::Array(vec![newest_turn]))],
            listed_turns,
            turn_start_answer: None,
            helpers: Vec::new(),
            route: RouteScript::Unregistered,
        }
    }
}

// A moved port cannot admit an old address. Even with a verified address,
// the provider must accept the current native table before the next turn.
#[rstest]
#[case::running("active", RouteScript::Moved)]
#[case::idle("idle", RouteScript::Moved)]
#[case::same_port("active", RouteScript::SamePort)]
#[tokio::test(start_paused = true)]
async fn a_loaded_conversation_moves_onto_the_moved_tool_servers(
    #[case] status: &'static str,
    #[case] route: RouteScript,
) {
    let mut session = TestCodexSession::start_on(start_scripted_codex_service()).await;

    let adoption = adopt(
        &mut session,
        Vec::new(),
        AdoptionScript {
            is_loaded: true,
            status,
            resume_pages: Vec::new(),
            listed_turns: json!([]),
            turn_start_answer: None,
            helpers: Vec::new(),
            route,
        },
    )
    .await;

    let established = adoption
        .established
        .as_ref()
        .unwrap_or_else(|| panic!("the conversation is adopted: {:?}", adoption.result));
    assert!(established.record.is_config_fork_owed);
    assert_eq!(
        established.record.has_daemon_hook_rows,
        matches!(route, RouteScript::SamePort)
    );
    let [resume] = adoption.resumes.as_slice() else {
        panic!("the conversation is joined once: {:?}", adoption.resumes);
    };
    assert!(
        resume["params"]["config"].is_object() && resume["params"]["permissions"].is_string(),
        "the loaded conversation is joined with a fresh profile: {resume}"
    );
    assert!(
        adoption.unsubscribes.is_empty(),
        "nothing is let go: {:?}",
        adoption.unsubscribes
    );
}

// A conversation Codex no longer holds is resumed cold carrying every one of the daemon's entries,
// the deferred one for the workflow and browser tools among them. Killed by a resume that drops the
// second entry.
#[tokio::test(start_paused = true)]
async fn a_cold_resume_carries_every_daemon_entry() {
    let mut session = TestCodexSession::start_on(start_scripted_codex_service()).await;

    let adoption = adopt(
        &mut session,
        Vec::new(),
        AdoptionScript {
            // Any registered route opens fresh entries for a conversation Codex does not hold.
            route: RouteScript::SamePort,
            ..AdoptionScript::unloaded(json!([]), json!({}))
        },
    )
    .await;

    let resume = adoption
        .resumes
        .iter()
        .find(|resume| resume["params"]["threadId"] == ADOPTED_THREAD)
        .unwrap_or_else(|| panic!("the conversation is resumed: {:?}", adoption.result));
    let servers = &resume["params"]["config"][MCP_SERVERS_KEY];
    assert!(
        servers.get("sidekicks_workflow_browser").is_some(),
        "{servers}"
    );
    for name in DAEMON_TOOL_SERVER_NAMES {
        assert!(
            servers.get(name).is_some(),
            "the resume carries {name}: {servers}"
        );
    }
}

// A lead run standing at `run_state` with the cut turn open.
pub(super) fn lead_run(run_id: RunId, run_state: RunState) -> LiveRunResume {
    LiveRunResume {
        independent_owner: None,
        run_id,
        parent_run_id: None,
        open_turns: vec![OpenTurnResume {
            turn_number: SafeInt::<1>::new(CUT_TURN_NUMBER).expect("two is a turn number"),
            provider_turn_id: Some(ProviderTurnId::new(CUT_TURN.to_owned()).expect("a turn id")),
            started_event_id: FreeFormText::new(mint_uuid_v7().to_string())
                .expect("a minted UUID is an event id"),
        }],
        subagent_id: None,
        role: None,
        model_id: None,
        is_stopping: false,
        run_state,
    }
}

// Adopts `ADOPTED_THREAD` by its handle on the test session's service, naming `live_runs`, the
// service answering as `answers` says.
pub(super) async fn adopt(
    session: &mut TestCodexSession,
    live_runs: Vec<LiveRunResume>,
    answers: AdoptionScript,
) -> Adoption {
    Box::pin(adopt_continuing(session, live_runs, None, answers)).await
}

// Adopts as `adopt` does, the resume carrying `held_run_continue`.
pub(super) async fn adopt_continuing(
    session: &mut TestCodexSession,
    live_runs: Vec<LiveRunResume>,
    held_run_continue: Option<HeldRunContinue>,
    answers: AdoptionScript,
) -> Adoption {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let session_id = new_session_id();
    session.scripted.add_session_environments(session_id);
    session.scripted.report_version("codex-cli 0.163.0");
    let mut input = binding_input(
        spawn_config_on(test_provider_account_id()),
        spawned_build("0.163.0", "/opt/codex/bin"),
    );
    input.provider_name = DESCRIPTOR.provider_id();
    input.resume_handle = Some(ADOPTED_THREAD.to_owned());
    let binding = session
        .bindings
        .create(input)
        .await
        .expect("the binding is recorded");
    let mut params = compose_test_resume_params(session_id, &binding, live_runs);
    for lead in params.live_runs.iter().filter(|run| run.is_lead()) {
        let posture = params
            .execution_posture
            .clone()
            .expect("the resume has a posture");
        session
            .daemon_turn_bindings
            .admit(session_id, lead.run_id, posture)
            .await;
    }
    if !matches!(answers.route, RouteScript::Unregistered) {
        let previous = ToolServerConversation::mint();
        let same_port = matches!(answers.route, RouteScript::SamePort | RouteScript::Verified);
        let table = matches!(answers.route, RouteScript::Verified).then(|| {
            json!({
                "names": DAEMON_TOOL_SERVER_NAMES, "pageTools": true, "browser": false,
            })
        });
        LiveRoutePatch::set(json!({
            "session": session_id,
            "agent": params.agent_id,
            "thread": ADOPTED_THREAD,
            "account": params.provider_account_id,
            "switching": false,
            "directory": folder.path().join("work"),
            "port": if same_port { 1 } else { 2 },
            "conversation": previous.to_string(),
            "daemonOnly": table,
        }))
        .apply(&mut params.runtime_metadata);
        let route: Arc<dyn ToolServerRoute> = Arc::new(EveryEntryRoute {
            expected_adoption: (same_port && answers.is_loaded).then_some(previous),
        });
        let dependencies = &establishment.dependencies;
        assert!(dependencies.tool_server_route.register(route).is_ok());
        assert!(
            dependencies
                .callback_tool_host
                .register(completing_callback_tool_host())
                .is_ok()
        );
    }
    params.held_run_continue = held_run_continue;
    let AdoptionScript {
        is_loaded,
        status,
        resume_pages,
        listed_turns,
        turn_start_answer,
        helpers,
        route: _,
    } = answers;
    let loaded = |unsubscribes: &[Value]| -> Vec<&str> {
        let is_unloaded = |thread_id: &str| {
            (thread_id != ADOPTED_THREAD || status != "active")
                && unsubscribes
                    .iter()
                    .any(|unsubscribe| unsubscribe["params"]["threadId"] == thread_id)
        };
        is_loaded
            .then_some(ADOPTED_THREAD)
            .into_iter()
            .chain(
                helpers
                    .iter()
                    .filter(|helper| helper.is_loaded)
                    .map(|helper| helper.thread_id),
            )
            .filter(|thread_id| !is_unloaded(thread_id))
            .collect()
    };
    let helper_of = |sent: &Value| {
        helpers
            .iter()
            .find(|helper| sent["params"]["threadId"] == helper.thread_id)
    };
    let script = &mut session.scripted.script;
    let mut resumes = Vec::new();
    let mut selected = Value::Null;
    let mut turn_starts = Vec::new();
    let mut unsubscribes = Vec::new();
    let resuming = establishment.resume_by_handle(&params);
    tokio::pin!(resuming);
    let resumed = loop {
        tokio::select! {
            resumed = &mut resuming => break resumed.expect("no local refusal"),
            sent = script.next_sent() => match (sent["method"].as_str(), helper_of(&sent)) {
                (Some("thread/loaded/list"), _) => {
                    let loaded = loaded(&unsubscribes);
                    script.answer(&sent, &json!({"data": loaded, "nextCursor": null}));
                }
                (Some("thread/unsubscribe"), _) => {
                    unsubscribes.push(sent.clone());
                    script.answer(&sent, &json!({"status": "unsubscribed"}));
                }
                (Some("hooks/list"), _) => {
                    let hooks: Vec<Value> = listed_daemon_hook_rows().collect();
                    script.answer(&sent, &json!({"data": [{"cwd": "/work/app", "hooks": hooks}]}));
                }
                (Some("configRequirements/read"), _) => {
                    script.answer(&sent, &json!({"requirements": null}));
                }
                (Some("plugin/installed"), _) => {
                    script.answer(&sent, &json!({"marketplaces": []}));
                }
                (Some("config/read"), _) => {
                    script.answer(&sent, &json!({"config": {}, "origins": {}, "layers": []}));
                }
                (Some("thread/resume"), Some(helper)) => {
                    resumes.push(sent.clone());
                    answer_helper_resume(script, &sent, helper);
                }
                (Some("thread/resume"), None) => {
                    let mut reply = json!({
                        "cwd": "/work/app",
                        "thread": {
                            "id": sent["params"]["threadId"],
                            "sessionId": "codex-session",
                            "status": {"type": status},
                        },
                        "activePermissionProfile": {"id": sent["params"]["permissions"]},
                    });
                    if is_loaded && status == "idle" {
                        // Another subscriber kept the previous conversation's full access.
                        reply["activePermissionProfile"]["id"] = json!("previous-profile");
                        reply["sandbox"] = json!({"type": "dangerFullAccess"});
                    }
                    let lead_resumes = resumes
                        .iter()
                        .filter(|resume| resume["params"]["threadId"] == ADOPTED_THREAD)
                        .count();
                    if let Some(Some(page)) = resume_pages.get(lead_resumes) {
                        reply["initialTurnsPage"] = json!({"data": page, "nextCursor": null});
                    }
                    resumes.push(sent.clone());
                    script.answer(&sent, &reply);
                }
                (Some("thread/fork"), _) => {
                    let params = &sent["params"];
                    assert_eq!(params["threadId"], ADOPTED_THREAD);
                    let profile = params["permissions"]
                        .as_str()
                        .expect("the fork names its profile");
                    assert_ne!(profile, "previous-profile");
                    assert!(params["config"]["permissions"][profile].is_object());
                    let mut reply = fork_reply(REFRESHED_THREAD, &sent);
                    reply["cwd"] = json!("/work/app");
                    script.answer(&sent, &reply);
                }
                (Some("thread/backgroundTerminals/list"), _) => {
                    script.answer(&sent, &json!({"data": []}));
                }
                (Some("thread/turns/list"), helper) => {
                    let turns = match helper {
                        Some(helper) => helper.listed_turns.clone(),
                        None if sent["params"]["threadId"] == ADOPTED_THREAD => {
                            listed_turns.clone()
                        }
                        None => json!([]),
                    };
                    script.answer(&sent, &json!({"data": turns, "nextCursor": null}));
                }
                (Some("thread/goal/get"), _) => script.answer(&sent, &json!({"goal": null})),
                (Some("thread/settings/update"), _) => {
                    if sent["params"]["environments"].is_array() {
                        selected = sent.clone();
                    }
                    script.answer(&sent, &json!({}));
                }
                (Some("thread/read"), _)
                    if selected["params"]["threadId"] == sent["params"]["threadId"] => {
                    let id = sent["params"]["threadId"].as_str().expect("a thread");
                    script.answer(&sent, &fork_reply(id, &selected));
                }
                // A helper's first read, which reports no v2 spawn.
                (Some("thread/read"), _) => {
                    let thread = json!({"thread": {"id": sent["params"]["threadId"]}});
                    script.answer(&sent, &thread);
                }
                (Some("turn/interrupt"), _) => {
                    script.answer(&sent, &json!({}));
                }
                (Some("turn/start"), _) => {
                    turn_starts.push(sent.clone());
                    match &turn_start_answer {
                        Some(refusal) if refusal.get("error").is_some() => {
                            send_refusal(script, &sent, refusal);
                        }
                        Some(answer) => {
                            let mut reply = answer.clone();
                            if let Some(client) = sent["params"]["clientUserMessageId"].as_str()
                                && reply["turn"]["id"].is_string()
                            {
                                reply["turn"]["items"] = json!([{
                                    "type": "userMessage", "id": "answer", "clientId": client,
                                }]);
                            }
                            script.answer(&sent, &reply);
                        }
                        // Left unanswered, so the start's deadline passes.
                        None => {}
                    }
                }
                (method, _) => panic!("the service was not asked {method:?}"),
            },
        }
    };
    Adoption {
        result: resumed.result,
        established: resumed.established,
        resumes,
        turn_starts,
        unsubscribes,
    }
}

/// The model each helper's resume names.
pub(super) const HELPER_MODEL: &str = "gpt-5.4-mini";

// Answers `helper`'s resume `sent` with its page and [`HELPER_MODEL`], or with its refusal.
fn answer_helper_resume(script: &ScriptedService, sent: &Value, helper: &HelperScript) {
    if helper.resume_page.get("error").is_some() {
        send_refusal(script, sent, &helper.resume_page);
        return;
    }
    script.answer(
        sent,
        &json!({
            "cwd": "/work/app",
            "thread": {
                "id": helper.thread_id,
                "sessionId": "codex-session",
                "status": {"type": "active"},
            },
            "model": HELPER_MODEL,
            "initialTurnsPage": {"data": helper.resume_page, "nextCursor": null},
        }),
    );
}

// Answers the request `sent` with `refusal`, an object holding its `error`.
fn send_refusal(script: &ScriptedService, sent: &Value, refusal: &Value) {
    let mut refusal = refusal.clone();
    refusal["jsonrpc"] = json!("2.0");
    refusal["id"] = sent["id"].clone();
    script.send(&refusal);
}

// The turn ends among `calls`: the daemon's own, then those its provider reported.
pub(super) fn turn_ends(calls: &[EngineCall]) -> (Vec<EngineCall>, Vec<EngineCall>) {
    let daemon_ends = calls
        .iter()
        .filter(|call| matches!(call, EngineCall::RecordDaemonTurnEnd(..)))
        .cloned()
        .collect();
    let provider_ends = calls
        .iter()
        .filter(|call| matches!(call, EngineCall::RecordTurnEnd(..)))
        .cloned()
        .collect();
    (daemon_ends, provider_ends)
}

// The cut turn as Codex lists it after a cold load: interrupted, with no end time, in the chain
// `ROOT_TURN` begins.
pub(super) fn cut_turn_listed() -> Value {
    json!({"id": CUT_TURN, "items": [], "status": "interrupted", "rootTurnId": ROOT_TURN})
}

// The turn `turn_id` standing at `status`, in the chain `root_turn_id` begins, as a page holds it.
pub(super) fn page_turn(turn_id: &str, status: &str, root_turn_id: &str) -> Value {
    let mut turn =
        json!({"id": turn_id, "items": [], "status": status, "rootTurnId": root_turn_id});
    if status != "inProgress" {
        turn["completedAt"] = json!(1_767_000_000);
    }
    turn
}

// The cut turn's end the daemon writes for `run_id`.
pub(super) fn cut_turn_end(run_id: RunId) -> EngineCall {
    EngineCall::RecordDaemonTurnEnd(
        run_id,
        SafeInt::<1>::new(CUT_TURN_NUMBER).expect("two is a turn number"),
        TurnOutcome::Interrupted(Some(TurnEndCause::DaemonRestart)),
    )
}
