use sidekicks_contracts::agent::tree::{AgentTreeMember, ChildHandle};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_store::events::session::read::session_read_bound;

use super::{Descendant, DescendantStop, SweepRoot, read_descendants};
use crate::agent_tree::read::tests::{HELPER_PROVIDER, SessionLog};

// The helper `handle` running in `carrying_run`, its newest own run `own_run` in `state`.
fn helper(
    carrying_run: RunId,
    handle: &ChildHandle,
    own_run: RunId,
    subagent_id: &str,
    state: RunState,
) -> Descendant {
    Descendant {
        member: AgentTreeMember::ProviderChild {
            run_id: carrying_run,
            child_handle: handle.clone(),
        },
        state,
        stop: DescendantStop::Helper {
            provider_name: ProviderId::new(HELPER_PROVIDER.to_owned()).expect("a provider id"),
            carrying_run_id: carrying_run,
            run_id: own_run,
            subagent_id: SubagentId::new(subagent_id.to_owned()).expect("a helper id"),
        },
    }
}

fn descendants(
    session: &SessionLog,
    root: SweepRoot,
    started_after: Option<i64>,
) -> Vec<Descendant> {
    let read_bound = session_read_bound(|_| None, &session.session_id, None);
    read_descendants(
        &session.connection,
        &session.session_id,
        &root,
        started_after,
        read_bound,
    )
    .expect("the descendants read")
}
