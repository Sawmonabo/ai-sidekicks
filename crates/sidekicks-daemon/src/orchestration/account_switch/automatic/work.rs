//! Read the actual invocations following a provider, including independent agents
//! and native helpers. Read each session's child heads together.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_session::agent_tree::read::invocation::read_child_invocations;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunStateReader, read_run_provider};
use sidekicks_store::events::session::ownership::writable;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};

use super::{Failure, Refusal};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Model {
    pub(super) session_id: SessionId,
    pub(super) id: ProviderToken,
    pub(super) larger: Option<SafeInt<1>>,
}

impl Model {
    pub(super) fn new(session_id: SessionId, binding: &AgentProviderBinding) -> Self {
        Self {
            session_id,
            id: binding.model_id.clone(),
            larger: binding.larger_window,
        }
    }
}

pub(super) struct Work {
    pub(super) live: HashSet<Model>,
    pub(super) stopped: HashMap<RunId, Model>,
}

pub(super) fn read(
    reader: &Connection,
    provider: &ProviderId,
    damaged: &DamagedFromSequenceReader,
    refusals: &HashMap<RunId, Refusal>,
) -> Result<Work, Failure> {
    let runs = RunStateReader::new(reader);
    let mut work = Work {
        live: HashSet::new(),
        stopped: HashMap::new(),
    };
    let mut children = HashMap::<SessionId, HashSet<RunId>>::new();
    let mut stopped = HashSet::new();
    let mut include =
        |session: SessionId, id: RunId, lead: bool, failed: bool| -> Result<(), Failure> {
            let Some(bound) = read_run_provider(reader, &id)? else {
                return Ok(());
            };
            if bound.provider != *provider
                || failed && refusals[&id].limit.provider_account_id != bound.account
                || read_binding(reader, &bound.binding_id)?
                    .is_none_or(|binding| binding.spawn_config.is_account_pinned)
            {
                return Ok(());
            }
            if failed {
                stopped.insert(id);
            }
            if lead {
                let agent = RunAgentReader::new(reader).read_agent_binding(&session, &id)?;
                work.include(provider, session, id, failed, &agent.binding);
            } else {
                children.entry(session).or_default().insert(id);
            }
            Ok(())
        };
    for run in runs.list_live_runs(None)? {
        include(run.run.session_id, run.run_id, run.is_lead(), false)?;
    }
    for (id, refusal) in refusals {
        let Some(run) = runs.read_run(id)? else {
            continue;
        };
        if run.version != i64::from(refusal.retry.expected_run_version)
            || !matches!(run.state, RunState::Failed | RunState::Interrupted)
            || !writable(reader, run.session_id)?
            || QueueItemReader::new(reader).has_newer_current_lead_run(id)?
        {
            continue;
        }
        if let Some(parentage) = runs.read_run_parentage(id)? {
            include(run.session_id, *id, parentage.parent_run_id.is_none(), true)?;
        }
    }
    for (session, heads) in children {
        let bound = session_read_bound(damaged, &session, None);
        let invocations = read_child_invocations(reader, &session, &heads, bound)?;
        for (id, binding) in invocations {
            work.include(provider, session, id, stopped.contains(&id), &binding);
        }
    }
    Ok(work)
}

impl Work {
    fn include(
        &mut self,
        provider: &ProviderId,
        session: SessionId,
        id: RunId,
        failed: bool,
        binding: &AgentProviderBinding,
    ) {
        if binding.provider_name != *provider || binding.provider_account_id.is_some() {
            return;
        }
        let model = Model::new(session, binding);
        if failed {
            self.stopped.insert(id, model);
        } else {
            self.live.insert(model);
        }
    }
}
