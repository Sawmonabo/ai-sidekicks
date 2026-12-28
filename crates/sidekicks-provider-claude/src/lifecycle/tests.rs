use std::error::Error;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::contract::params_and_results::{
    RunOpening, RunOpeningItem, StartRunParams,
};
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::port::permission_ask::{McpToolAsk, ProviderAskAction};
use sidekicks_provider::port::session_rules::{SessionRuleCheck, SessionRulePort};

use crate::session::scripted::binding_id;
use crate::session::scripted::driver::ScriptedDriver;

mod account_switch;
mod bring_up;
mod daemon_stop;
mod held_calls;
mod level_moves;
mod project_rules;
mod restarts;
mod resumed_runs;
mod session_controls;
mod side_question;
mod staged_reviews;

/// Longer than every restart's wait, so a restart that would come has come.
const RESTART_WAITS_PASSED: Duration = Duration::from_secs(5);

/// Real time long enough for a relaunch the paused clock ran past to record its start, which waits
/// on the spawner thread.
const RESTART_START_PASSED: Duration = Duration::from_secs(1);

// The provider reads the rule after the daemon's record lands.
struct RecordedRule(ProviderAskRule);

impl SessionRulePort for RecordedRule {
    fn read_session_rules(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<Vec<ProviderAskRule>, Box<dyn Error + Send + Sync>>> {
        let rule = self.0.clone();
        async move { Ok(vec![rule]) }.boxed()
    }

    fn check_rule(
        &self,
        _session_id: SessionId,
        _action: ProviderAskAction,
        _mcp_tool: Option<McpToolAsk>,
    ) -> BoxFuture<'_, Result<SessionRuleCheck, Box<dyn Error + Send + Sync>>> {
        async { Ok(SessionRuleCheck::Continue) }.boxed()
    }
}

// Each turn belongs to the agent that opened this session, even across a relaunch.
fn start_params(fixture: &ScriptedDriver, session_id: SessionId, run_id: RunId) -> StartRunParams {
    let live = fixture
        .driver
        .composed_parts()
        .expect("composed")
        .slots()
        .live_session(session_id)
        .expect("the session is live");
    StartRunParams {
        run_id,
        opening: RunOpening {
            session_id,
            binding_id: binding_id("lead"),
            agent_id: live.agent_id,
            message_id: QueueItemId::new(&mint_uuid_v7().to_string())
                .expect("a minted UUID is an item id"),
            item: RunOpeningItem::Message {
                content: MessageText::new("go".to_owned()).expect("the words fit"),
                attachments: Vec::new(),
                skills: Vec::new(),
            },
        },
        origin: OutboundTextOrigin::HumanText,
        model: None,
        larger_window: None,
        effort: None,
        conversation_history: None,
        output_speed: None,
        options: Vec::new(),
        output_speed_for_turn: None,
        delivery: None,
        output_schema: None,
        step_bound: None,
    }
}
