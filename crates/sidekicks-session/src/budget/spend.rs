//! A session's spend folded from its log: each priced token row's figure lands on its row's run,
//! and from there on the agent that run belongs to and every agent above it. A provider's helper
//! counts under its handle, beneath the run its node's newest own run names as its parent, so a
//! helper's own runs fold under one member and a corrected parent moves its spend with it. A row
//! no pair has priced yet carries no figure; nothing here splits or reprices a figure.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::cost::{
    AgentSpend, SessionCostReceiptAccountRow, SessionCostReceiptProvider,
    SessionCostReceiptVoiceRow, UsdMicros,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use crate::agent_tree::store::read_child_handle;
use crate::run::agent::queued_run_agent_sql;
use crate::usage_record::reads::TOKEN_COUNT_SUM_SQL;

/// The spend fold reads the session's prices, runs and permission check notice.
pub const SESSION_SPEND_STATEMENT_CAPACITY: usize = 3;

/// The first cost-feed outage affecting billed permission checks, if any.
/// A missing price on a known request is a separate case with a real token row.
/// Fails if the notice or its stored id cannot be read.
pub fn unpriced_permission_checks(
    reader: &Connection,
    session: SessionId,
    bound: i64,
) -> rusqlite::Result<Option<FreeFormText<EVENT_FIELD_MAX_LEN>>> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT notice.id FROM session_events AS notice
         WHERE notice.session_id = @session AND notice.type = '{posted}'
           AND {readable}
           AND CASE WHEN json_valid(notice.payload) THEN
                   json_extract(notice.payload, '$.kind') = 'unpricedPermissionChecks' END
         ORDER BY notice.sequence LIMIT 1",
            posted = SessionEventType::SessionNoticePosted.as_str(),
            readable = readable_event_sql("notice"),
        )
    });
    reader
        .prepare_cached(&SQL)?
        .query_row(
            named_params! {"@session":session.text().as_str(),"@read_bound":bound},
            |row| text_column(row, 0, FreeFormText::new),
        )
        .optional()
}

// Each token row's first pair, by its `usage.cost.updated` row's place in the log, with the run of
// the token row it names: a row is priced once, so a later pair naming it again counts nothing.
// The run is `NULL` for a row no run owns, whose figure counts toward the session alone. Rows in a
// range the session skipped are left out.
static SELECT_SPEND_SQL: LazyLock<String> = LazyLock::new(|| {
    let cost_updated = SessionEventType::UsageCostUpdated.as_str();
    let recorded = SessionEventType::UsageTokenCountRecorded.as_str();
    format!(
        "WITH priced AS (
        SELECT json_extract(pair.value, '$.eventId') AS event_id,
               json_extract(pair.value, '$.costUsdMicros') AS figure,
               ROW_NUMBER() OVER (PARTITION BY json_extract(pair.value, '$.eventId')
                                  ORDER BY cost.sequence, pair.key) AS place
          FROM session_events AS cost
          JOIN json_each(cost.payload, '$.pricedEvents') AS pair
         WHERE cost.session_id = @session_id AND cost.type = '{cost_updated}'
           AND {outside_cost})
SELECT token.run_id, SUM(priced.figure),
       json_extract(token.payload, '$.providerName') AS provider_name,
       json_extract(token.payload, '$.providerAccountId') AS charged_account,
       account.billing_mode, {TOKEN_COUNT_SUM_SQL}, NULL AS seconds,
       MIN(token.sequence) AS first_sequence
  FROM session_events AS token
  LEFT JOIN priced ON token.id = priced.event_id AND priced.place = 1
  LEFT JOIN provider_accounts AS account
    ON account.account_id = json_extract(token.payload, '$.providerAccountId')
 WHERE token.session_id = @session_id AND token.type = '{recorded}' AND {outside_token}
 GROUP BY token.run_id, provider_name, charged_account
 UNION ALL
SELECT NULL, SUM(usd_micros), provider_name, NULL, NULL, NULL, SUM(elapsed_ms) / 1000,
       MIN(after_sequence)
  FROM session_voice_calls WHERE session_id = @session_id GROUP BY provider_name
 ORDER BY first_sequence",
        outside_cost = outside_skipped_ranges_sql("cost"),
        outside_token = outside_skipped_ranges_sql("token"),
    )
});

// The session's runs as the runs projection holds them, a corrected parent included: each run's
// parent, the handle of the helper whose start names it as its own run with the parent of that
// helper's newest own run, and the agent its queued row names. A start in a range the session
// skipped names no helper.
static SELECT_RUN_MEMBERS_SQL: LazyLock<String> = LazyLock::new(|| {
    let started = SessionEventType::AgentSubagentStarted.as_str();
    let queued = SessionEventType::AgentRunQueued.as_str();
    format!(
        "SELECT run.run_id, run.parent_run_id, node.child_handle, newest.parent_run_id, {agent}
  FROM runs AS run
  LEFT JOIN session_events AS started
    ON started.session_id = run.session_id
   AND started.type = '{started}'
   AND json_extract(started.payload, '$.childRunId') = run.run_id
   AND {outside_started}
  LEFT JOIN agent_tree_nodes AS node
    ON node.session_id = run.session_id
   AND node.provider_name = json_extract(started.payload, '$.provider')
   AND node.subagent_id = json_extract(started.payload, '$.subagentId')
  LEFT JOIN runs AS newest ON newest.run_id = node.own_run_id
  LEFT JOIN session_events AS queued
    ON queued.session_id = run.session_id
   AND queued.type = '{queued}'
   AND queued.run_id = run.run_id
 WHERE run.session_id = @session_id",
        agent = queued_run_agent_sql("queued"),
        outside_started = outside_skipped_ranges_sql("started"),
    )
});

/// A session's committed spend and each agent's share of it, as one fold of its log made them.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSpend {
    /// Every priced row's figure, a row no run owns included.
    pub committed: UsdMicros,
    /// Each agent the session's priced rows reach, its own spend and its subtree's.
    pub agent_spend: Vec<AgentSpend>,
    /// The same figures by provider and account in order of first use.
    pub providers: Vec<SessionCostReceiptProvider>,
}

/// Why a session's spend was not folded.
#[derive(Debug, thiserror::Error)]
pub enum SessionSpendReadError {
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("the session's spend could not be read")]
    Read(#[from] rusqlite::Error),
    /// A total is past what the wire carries.
    #[error("a spend total is past 2^53 - 1")]
    FigureOutOfRange,
}

// One run as the fold walks it: its parent and the place in the members' list of the member it
// belongs to, if any names one.
struct RunMember {
    parent_run_id: Option<RunId>,
    member: Option<usize>,
}

// The session's runs by id, and each member they name once, in the order the runs named them.
#[derive(Default)]
struct RunMembers {
    runs: HashMap<RunId, RunMember>,
    members: Vec<AgentTreeMember>,
}

impl RunMembers {
    fn insert(
        &mut self,
        run_id: RunId,
        parent_run_id: Option<RunId>,
        member: Option<AgentTreeMember>,
    ) {
        let member = member.map(|member| {
            self.members
                .iter()
                .position(|held| *held == member)
                .unwrap_or_else(|| {
                    self.members.push(member);
                    self.members.len() - 1
                })
        });
        self.runs.insert(
            run_id,
            RunMember {
                parent_run_id,
                member,
            },
        );
    }
}

/// Folds `session_id`'s spend from its log: each pair lands on its token row's run, counts as the
/// own spend of the member that run belongs to and in the subtree of every member above it.
/// Fails with [`SessionSpendReadError`] when SQLite or a stored column does, or a total passes
/// 2^53 - 1.
pub fn read_session_spend(
    reader: &Connection,
    session_id: &SessionId,
) -> Result<SessionSpend, SessionSpendReadError> {
    let session = session_id.text();
    let mut runs = RunMembers::default();
    let mut members_statement = reader.prepare_cached(&SELECT_RUN_MEMBERS_SQL)?;
    let mut rows = members_statement.query(named_params! {"@session_id": session.as_str()})?;
    while let Some(row) = rows.next()? {
        let run_id = text_column(row, 0, |text| RunId::new(&text))?;
        let parent_run_id = optional_text_column(row, 1, |text| RunId::new(&text))?;
        let child_handle = optional_text_column(row, 2, read_child_handle)?;
        let helper_parent = optional_text_column(row, 3, |text| RunId::new(&text))?;
        let agent_id = optional_text_column(row, 4, |text| AgentId::new(&text))?;
        // A helper counts under its handle beneath its newest own run's parent, and every own run
        // of it walks on from there, so an older own run's spend follows the helper's one parent.
        // A helper's run whose node has no parent yet counts toward the runs above it alone; any
        // other run counts under the agent its queued row names.
        let (member, parent_run_id) = match (child_handle, helper_parent) {
            (Some(child_handle), Some(helper_parent)) => (
                Some(AgentTreeMember::ProviderChild {
                    run_id: helper_parent,
                    child_handle,
                }),
                Some(helper_parent),
            ),
            (Some(_), None) => (None, parent_run_id),
            (None, _) => (
                agent_id.map(|agent_id| AgentTreeMember::Agent { agent_id }),
                parent_run_id,
            ),
        };
        runs.insert(run_id, parent_run_id, member);
    }
    drop(rows);
    drop(members_statement);
    let mut statement = reader.prepare_cached(&SELECT_SPEND_SQL)?;
    let mut rows = statement.query(named_params! {"@session_id": session.as_str()})?;
    let mut providers: Vec<SessionCostReceiptProvider> = Vec::new();
    let mut committed = 0;
    // Each member's own and subtree totals by its place in the members' list, `None` until a
    // priced row reaches it.
    let mut totals: Vec<Option<(u64, u64)>> = vec![None; runs.members.len()];
    while let Some(row) = rows.next()? {
        let provider_name = text_column(row, 2, closed_word)?;
        let index = providers
            .iter()
            .position(|provider| provider.provider_name == provider_name)
            .unwrap_or_else(|| {
                providers.push(SessionCostReceiptProvider {
                    provider_name,
                    accounts: Vec::new(),
                    voice: None,
                    subtotal_usd_micros: UsdMicros(SafeInt::ZERO),
                });
                providers.len() - 1
            });
        let provider = &mut providers[index];
        let cost = optional_safe_int_column(row, 1)?.map(UsdMicros);
        if let Some(seconds) = optional_safe_int_column(row, 6)? {
            provider.voice = Some(SessionCostReceiptVoiceRow {
                seconds,
                usd_micros: cost,
            });
        } else {
            let provider_account_id = text_column(row, 3, closed_word)?;
            let tokens = safe_int_column::<0>(row, 5)?;
            if let Some(account) = provider
                .accounts
                .iter_mut()
                .find(|account| account.provider_account_id == provider_account_id)
            {
                account.tokens = SafeInt::new(account.tokens.get() + tokens.get())
                    .ok_or(SessionSpendReadError::FigureOutOfRange)?;
                if let Some(figure) = cost {
                    account.usd_micros = Some(usd_micros(
                        account.usd_micros.map_or(0, |value| value.0.get()) + figure.0.get(),
                    )?);
                }
            } else {
                provider.accounts.push(SessionCostReceiptAccountRow {
                    provider_account_id,
                    billing_mode: optional_text_column(row, 4, closed_word)?.unwrap_or(
                        sidekicks_contracts::provider::account::record::BillingMode::Unknown,
                    ),
                    tokens,
                    usd_micros: cost,
                });
            }
        }
        let Some(cost) = cost else { continue };
        let figure = cost.0.get();
        provider.subtotal_usd_micros = usd_micros(provider.subtotal_usd_micros.0.get() + figure)?;
        committed = usd_micros(committed + figure)?.0.get();
        let run_id = optional_text_column(row, 0, |text| RunId::new(&text))?;
        let mut reached: Vec<usize> = Vec::new();
        let mut walked: Vec<RunId> = Vec::new();
        let mut next = run_id;
        while let Some(current) = next {
            // A broken store's parent cycle ends the walk instead of looping.
            if walked.contains(&current) {
                break;
            }
            walked.push(current);
            let Some(run) = runs.runs.get(&current) else {
                break;
            };
            if let Some(member) = run.member
                && !reached.contains(&member)
            {
                // Own spend only for the member of the row's own run.
                let is_own = walked.len() == 1;
                reached.push(member);
                let (own, subtree) = totals[member].get_or_insert((0, 0));
                if is_own {
                    *own = own
                        .checked_add(figure)
                        .ok_or(SessionSpendReadError::FigureOutOfRange)?;
                }
                *subtree = subtree
                    .checked_add(figure)
                    .ok_or(SessionSpendReadError::FigureOutOfRange)?;
            }
            next = run.parent_run_id;
        }
    }
    let agent_spend = runs
        .members
        .into_iter()
        .zip(totals)
        .filter_map(|(agent, total)| total.map(|(own, subtree)| (agent, own, subtree)))
        .map(|(agent, own, subtree)| {
            Ok(AgentSpend {
                agent,
                own_usd_micros: usd_micros(own)?,
                subtree_usd_micros: usd_micros(subtree)?,
            })
        })
        .collect::<Result<Vec<_>, SessionSpendReadError>>()?;
    Ok(SessionSpend {
        committed: usd_micros(committed)?,
        agent_spend,
        providers,
    })
}

fn usd_micros(total: u64) -> Result<UsdMicros, SessionSpendReadError> {
    SafeInt::new(total)
        .map(UsdMicros)
        .ok_or(SessionSpendReadError::FigureOutOfRange)
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};
    use serde_json::json;
    use sidekicks_contracts::agent::tree::{AgentTreeMember, ChildHandle};
    use sidekicks_contracts::event::registry::SessionEventType;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::run::queued::ChildRunProvenance;
    use sidekicks_contracts::run::state::RunState;
    use sidekicks_contracts::session::cost::{AgentSpend, UsdMicros};
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_store::events::session::read::session_read_bound;

    use super::{SessionSpend, read_session_spend};
    use crate::agent_tree::read::read_agent_tree;
    use crate::agent_tree::read::tests::{SessionLog, agent_id, at, head, helper_link};

    // Writes a token row of 10 input and 5 output tokens on `run_id` and answers its event id.
    fn token_row(log: &mut SessionLog, run_id: RunId, second: u32) -> String {
        let session_id = log.session_id;
        let sequence = log.event(
            SessionEventType::UsageTokenCountRecorded,
            &json!({
                "sessionId": session_id,
                "runId": run_id,
                "providerName": "test-provider",
                "providerAccountId": "test-account",
                "inputTokens": 10,
                "outputTokens": 5,
            }),
            Some(run_id),
            &at(second),
        );
        log.connection
            .query_row(
                "SELECT id FROM session_events WHERE session_id = ?1 AND sequence = ?2",
                params![session_id.text().as_str(), sequence],
                |row| row.get(0),
            )
            .expect("the test reads its row's id")
    }

    // Writes one priced request naming each `(event id, figure)` pair, on the session alone.
    fn price(log: &mut SessionLog, pairs: &[(&str, u64)], second: u32) {
        let session_id = log.session_id;
        let total: u64 = pairs.iter().map(|(_, figure)| figure).sum();
        let priced: Vec<_> = pairs
            .iter()
            .map(|(event_id, figure)| json!({ "eventId": event_id, "costUsdMicros": figure }))
            .collect();
        log.event(
            SessionEventType::UsageCostUpdated,
            &json!({
                "sessionId": session_id,
                "costUsdMicros": total,
                "costSource": "providerReported",
                "pricedEvents": priced,
            }),
            None,
            &at(second),
        );
    }

    fn fold(reader: &Connection, session_id: &SessionId) -> SessionSpend {
        read_session_spend(reader, session_id).expect("the spend folds")
    }

    fn usd(figure: u64) -> UsdMicros {
        UsdMicros(SafeInt::new(figure).expect("a test figure is a safe integer"))
    }

    fn spend_of<'spend>(
        spend: &'spend SessionSpend,
        member: &AgentTreeMember,
    ) -> &'spend AgentSpend {
        spend
            .agent_spend
            .iter()
            .find(|entry| entry.agent == *member)
            .expect("the member has spend")
    }

    fn subagent_rows(log: &SessionLog) -> i64 {
        log.connection
            .query_row(
                "SELECT COUNT(*) FROM session_events WHERE type LIKE 'agent.subagent.%'",
                [],
                |row| row.get(0),
            )
            .expect("the test counts the helper rows")
    }

    // A helper resumed into a second own run: both runs' spend folds under its one handle beneath
    // the lead's run, the lead's subtree holds it, the tree read shows the same figure, and the
    // fold writes no helper row. Killed by a fold keyed on the run alone (two members) and by a
    // fold that appends a row.
    #[test]
    fn a_helpers_two_own_runs_fold_under_one_handle_in_its_parents_subtree() {
        let mut log = SessionLog::new();
        let lead_run = log.run(None, RunState::Running, log.lead, &at(0));
        let first_own = log.own_run(lead_run, "helper-1", RunState::Completed, &at(1));
        let handle: ChildHandle = log.node(first_own, "helper-1", None, &at(1));
        let second_own = log.own_run(lead_run, "helper-1", RunState::Running, &at(2));
        log.bind(&handle, second_own, &at(2));
        let lead_row = token_row(&mut log, lead_run, 3);
        let first_row = token_row(&mut log, first_own, 4);
        let second_row = token_row(&mut log, second_own, 5);
        price(
            &mut log,
            &[(&lead_row, 1_000), (&first_row, 300), (&second_row, 200)],
            6,
        );
        let helper_rows = subagent_rows(&log);

        let spend = fold(&log.connection, &log.session_id);

        let helper = AgentTreeMember::ProviderChild {
            run_id: lead_run,
            child_handle: handle.clone(),
        };
        let lead = AgentTreeMember::Agent { agent_id: log.lead };
        assert_eq!(
            spend
                .agent_spend
                .iter()
                .filter(|entry| matches!(entry.agent, AgentTreeMember::ProviderChild { .. }))
                .count(),
            1
        );
        assert_eq!(spend_of(&spend, &helper).own_usd_micros, usd(500));
        assert_eq!(spend_of(&spend, &helper).subtree_usd_micros, usd(500));
        assert_eq!(spend_of(&spend, &lead).own_usd_micros, usd(1_000));
        assert_eq!(spend_of(&spend, &lead).subtree_usd_micros, usd(1_500));
        assert_eq!(spend.committed, usd(1_500));
        let read_bound = session_read_bound(|_| None, &log.session_id, None);
        let tree = read_agent_tree(
            &log.connection,
            &log.session_id,
            read_bound,
            &spend.agent_spend,
        )
        .expect("the tree reads");
        assert_eq!(head(helper_link(&tree, &handle)).spend_usd_micros, usd(500));
        assert_eq!(subagent_rows(&log), helper_rows);
    }

    // Each pair of one priced request lands on its own row's run; a row no pair names yet carries
    // no figure, and once its pair arrives it counts exactly once. Killed by a figure split across
    // the request's runs and by a row counted twice.
    #[test]
    fn each_pair_lands_on_its_rows_run_and_an_unpriced_row_is_priced_once() {
        let mut log = SessionLog::new();
        let lead_run = log.run(None, RunState::Running, log.lead, &at(0));
        let bridged_agent = agent_id();
        let bridged_run = log.run(
            Some((lead_run, ChildRunProvenance::BridgeRun)),
            RunState::Running,
            bridged_agent,
            &at(1),
        );
        let lead_row = token_row(&mut log, lead_run, 2);
        let bridged_row = token_row(&mut log, bridged_run, 3);
        let unpriced_row = token_row(&mut log, bridged_run, 4);
        price(&mut log, &[(&lead_row, 700), (&bridged_row, 40)], 5);

        let lead = AgentTreeMember::Agent { agent_id: log.lead };
        let bridged = AgentTreeMember::Agent {
            agent_id: bridged_agent,
        };
        let before = fold(&log.connection, &log.session_id);
        assert_eq!(spend_of(&before, &lead).own_usd_micros, usd(700));
        assert_eq!(spend_of(&before, &bridged).own_usd_micros, usd(40));
        assert_eq!(before.committed, usd(740));
        let account = &before.providers[0].accounts[0];
        assert_eq!(account.tokens.get(), 45);
        assert_eq!(account.usd_micros, Some(before.committed));

        price(&mut log, &[(&unpriced_row, 9)], 6);
        let after = fold(&log.connection, &log.session_id);
        assert_eq!(spend_of(&after, &lead).own_usd_micros, usd(700));
        assert_eq!(spend_of(&after, &lead).subtree_usd_micros, usd(749));
        assert_eq!(spend_of(&after, &bridged).own_usd_micros, usd(49));
        assert_eq!(after.committed, usd(749));
        assert_eq!(after.providers[0].subtotal_usd_micros, after.committed);
    }

    // A session whose spend passed its limit before a restart reads over it on a fresh connection
    // before anything else of the session is read: the fold takes the log, never a total held in
    // memory. Killed by a fold that starts empty after a restart.
    #[test]
    fn a_session_over_its_limit_before_a_restart_folds_over_it_at_once() {
        let mut log = SessionLog::new();
        let lead_run = log.run(None, RunState::Running, log.lead, &at(0));
        let row = token_row(&mut log, lead_run, 1);
        price(&mut log, &[(&row, 2_500)], 2);
        let limit = usd(2_000);

        let restarted = log.database.opener()().expect("the test opens its database again");
        let spend = fold(&restarted, &log.session_id);

        assert!(spend.committed.0.get() > limit.0.get());
        assert_eq!(spend.committed, usd(2_500));
    }
}
