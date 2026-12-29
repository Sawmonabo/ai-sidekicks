//! The lead's recent exchanges. Read words only after the payer and deadline are known.
//! A child, an earlier conversation or an undone branch cannot supply a recap.

use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::transcript::operations::USAGE_RECEIPT_EVENT_TYPES;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::observer::window_store::query_usage_windows;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::run::agent::{RunAgentReader, SessionLead};
use sidekicks_session::run::conversation_anchors::ConversationRuns;
use sidekicks_session::run::stored_leg::read_lead_binding_on;
use sidekicks_session::run::transitions::RUN_TERMINAL_STATES_SQL;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::content::codec::{StoredBodyColumns, stored_body_columns_sql};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_store::events::session::usage::charged_run_sql;

const EXCHANGES: usize = 8;

pub(super) struct Selection {
    pub(super) lead: SessionLead,
    pub(super) revision: i64,
    pub(super) leg: RuntimeBinding,
    pub(super) payer: RegisteredAccount,
    pub(super) completed: Vec<i64>,
    pub(super) ended_at: i64,
    after: i64,
    bound: i64,
}

// The isolated pass itself records usage on the session, without moving its conversation.
static IDLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions WHERE id = @session AND state = @active
       AND workflow_definition_id IS NULL AND pending_working_folder IS NULL
       AND @cursor <= (SELECT max(sequence) FROM session_events WHERE session_id = @session)
       AND NOT EXISTS (SELECT 1 FROM session_events WHERE session_id = @session
                        AND sequence > @cursor AND type NOT IN ({receipts}))
       AND NOT EXISTS (SELECT 1 FROM runs WHERE session_id = @session AND state NOT IN ({}))
       AND NOT EXISTS (SELECT 1 FROM queue_items WHERE session_id = @session AND state = @queued)",
        *RUN_TERMINAL_STATES_SQL,
        receipts = sql_list_of(USAGE_RECEIPT_EVENT_TYPES.map(SessionEventType::as_str))
    )
});

// Stop at the most recent rollback rather than excerpting superseded work.
static COMPLETIONS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT e.sequence, e.occurred_at, e.run_id FROM session_events e
       JOIN runs r ON e.run_id = r.run_id AND r.session_id = @session
      WHERE e.session_id = @session AND e.type = @completed AND r.parent_run_id IS NULL
        AND e.historical = 0 AND json_extract(e.payload, '$.childRunId') IS NULL
        AND {} AND e.sequence > @after ORDER BY e.sequence DESC LIMIT @limit",
        readable_event_sql("e")
    )
});

impl Selection {
    pub(super) fn read(
        db: &Connection,
        providers: &ProviderRegistry,
        session: SessionId,
        cursor: i64,
    ) -> rusqlite::Result<Option<Self>> {
        let id = session.text();
        if !db.prepare(&IDLE)?.exists(named_params! {
            "@session": id.as_str(), "@cursor": cursor,
            "@active": <&'static str>::from(SessionState::Active),
            "@queued": <&'static str>::from(QueueItemState::Queued),
        })? {
            return Ok(None);
        }
        let bound = cursor + 1;
        let Some(selected) = read_lead_binding_on(db, &session, bound, None, true)? else {
            return Ok(None);
        };
        let Some(leg) = selected.binding else {
            return Ok(None);
        };
        let lead = selected.lead;
        if read_agent_row(db, &lead.agent_id)?.is_none_or(|agent| agent.pending_switch.is_some()) {
            return Ok(None);
        }
        let Some(payer) = query_registered_account(db, &leg.spawn_config.provider_account_id)?
        else {
            return Ok(None);
        };
        if payer.provider != lead.binding.provider_name
            || !lead
                .binding
                .provider_account_id
                .as_ref()
                .map_or(payer.is_default, |pin| pin == &payer.account_id)
            || payer
                .health
                .as_ref()
                .is_none_or(|health| health.state != ProviderAccountHealthState::Authenticated)
            || !has_quota(db, providers, &lead, &payer)?
        {
            return Ok(None);
        }

        let mut after: i64 = db.query_row(
            "SELECT coalesce(max(sequence), 0) FROM session_events
              WHERE session_id = ? AND type = ? AND sequence < ?",
            rusqlite::params![
                id.as_str(),
                SessionEventType::AgentRunRolledBack.as_str(),
                bound
            ],
            |row| row.get(0),
        )?;
        // A replacement login may keep the account id. Check only the selected runs.
        let mut changed_login = db.prepare(&format!(
            "SELECT 1 FROM session_events AS token
              WHERE token.session_id = ? AND token.type = ? AND json_valid(token.payload)
                AND ({}) = ?
                AND (json_extract(token.payload, '$.providerAccountId') <> ?
                  OR json_extract(token.payload, '$.credentialGeneration') <> ?)",
            charged_run_sql()
        ))?;
        let mut completions = db.prepare(&COMPLETIONS)?;
        let mut rows = completions.query(named_params! {
            "@session": id.as_str(), "@read_bound": bound, "@after": after,
            "@completed": SessionEventType::AgentTurnCompleted.as_str(), "@limit": EXCHANGES + 1,
        })?;
        let Some(first) = rows.next()? else {
            return Ok(None);
        };
        let Some(ended_at) = text_column(first, 1, WireInstant::try_from)?.unix_millisecond()
        else {
            return Ok(None);
        };
        let owners = ConversationRuns::lead(db, session, &leg.id, cursor)?;
        let agents = RunAgentReader::new(db);
        let mut runs = Vec::new();
        let mut completed = Vec::new();
        let mut row = first;
        loop {
            let run = text_column(row, 2, |text| RunId::new(&text))?;
            let sequence = row.get(0)?;
            if completed.len() == EXCHANGES {
                after = sequence;
                break;
            }
            if !runs.contains(&run) {
                if !owners.contains(run)
                    || agents.read_admitted_account(&session, &run).as_ref().ok()
                        != Some(&payer.account_id)
                    || changed_login.exists(rusqlite::params![
                        id.as_str(),
                        SessionEventType::UsageTokenCountRecorded.as_str(),
                        run.text().as_str(),
                        payer.account_id.as_str(),
                        i64::from(payer.credential_generation),
                    ])?
                {
                    after = sequence;
                    break;
                }
                runs.push(run);
            }
            completed.push(sequence);
            let Some(next) = rows.next()? else { break };
            row = next;
        }
        if runs.first() != Some(&leg.run_id) {
            return Ok(None);
        }
        Ok(Some(Self {
            lead,
            revision: selected.sequence,
            leg,
            payer,
            completed,
            ended_at,
            after,
            bound,
        }))
    }

    pub(super) fn excerpts(&self) -> Excerpts {
        Excerpts {
            completed: self.completed.clone(),
            after: self.after,
            bound: self.bound,
        }
    }
}

pub(super) struct Excerpts {
    completed: Vec<i64>,
    after: i64,
    bound: i64,
}

impl Excerpts {
    pub(super) fn read(
        &self,
        db: &Connection,
        session: SessionId,
        budget: usize,
    ) -> rusqlite::Result<Option<String>> {
        let completed = serde_json::to_string(&self.completed).expect("sequences serialize");
        let mut prompts = db.prepare(&PROMPTS)?;
        let mut prompts = prompts.query(named_params! {
            "@session": session.text().as_str(), "@read_bound": self.bound,
            "@after": self.after, "@completed": completed,
            "@start": SessionEventType::AgentTurnStarted.as_str(),
            "@steer": SessionEventType::AgentTurnSteered.as_str(),
            "@admitted": SessionEventType::AgentQueueItemAdmitted.as_str(),
            "@user": SessionEventType::UserMessageSent.as_str(), "@limit": EXCHANGES,
        })?;
        let mut replies = db.prepare(&REPLIES)?;
        let mut blocks = Vec::new();
        let mut left = budget;
        while left > 0
            && let Some(prompt) = prompts.next()?
        {
            let taken: i64 = prompt.get(0)?;
            let request: String = prompt.get(1)?;
            let before: i64 = prompt.get(2)?;
            let run: String = prompt.get(3)?;
            let mut pieces = replies.query(named_params! {
                "@session": session.text().as_str(), "@read_bound": before, "@after": taken,
                "@run": run, "@agent": SessionEventType::AgentMessageSent.as_str(),
            })?;
            // Read streamed text in order. Label the whole answer, not each piece. A long
            // reply must never consume the space for its own request.
            let mut answer = String::new();
            while answer.len() <= left
                && let Some(piece) = pieces.next()?
            {
                if !answer.is_empty() && piece.get::<_, bool>(0)? {
                    answer.push_str("\n\n");
                }
                if let Some(body) = StoredBodyColumns::read(piece, 1)?.decode_stretch(
                    1,
                    0,
                    left + 1 - answer.len().min(left),
                )? {
                    answer.push_str(&body.text);
                }
            }
            let (request, answer) = (request.trim(), answer.trim());
            if request.is_empty() {
                continue;
            }
            let overhead = "User: \n\nAssistant: \n\n".len();
            if !blocks.is_empty() && request.len() + answer.len() + overhead > left {
                break;
            }
            let available = left.saturating_sub(overhead);
            let user = excerpt(request, available - answer.len().min(available / 2));
            let reply = excerpt(answer, available - user.len());
            let block = if reply.is_empty() {
                format!("User: {user}")
            } else {
                format!("User: {user}\n\nAssistant: {reply}")
            };
            left = left.saturating_sub(block.len() + 2);
            blocks.push(block);
        }
        blocks.reverse();
        Ok((!blocks.is_empty()).then(|| blocks.join("\n\n")))
    }
}

fn excerpt(text: &str, limit: usize) -> String {
    const GAP: &str = "\n[…]\n";
    if text.len() <= limit {
        return text.to_owned();
    }
    let Some(keep) = limit.checked_sub(GAP.len()) else {
        return text[..text.floor_char_boundary(limit)].to_owned();
    };
    let prefix = text.floor_char_boundary(keep / 2);
    let suffix = text.ceil_char_boundary(text.len() - keep / 2);
    format!("{}{GAP}{}", &text[..prefix], &text[suffix..])
}

// A queued message can predate the preceding reply. Cut the answer at the next take in
// the same completed turn, including steers that are themselves ineligible for a recap.
// The first checkpoint identifies the opener. The admission confirming its recipient
// may land after the last completion, so only the session cursor bounds that evidence.
static PROMPTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH takes AS (
         SELECT t.sequence, t.run_id,
                lead(t.sequence, 1, c.sequence) OVER
                    (PARTITION BY c.sequence ORDER BY t.sequence) AS until_sequence,
                CASE WHEN t.type = @steer THEN json_extract(t.payload, '$.messageId')
                     ELSE (SELECT coalesce(p.turn_opening_id, json_extract(m.payload, '$.queueItemId'))
                             FROM session_checkpoints p
                             LEFT JOIN session_events m ON m.session_id = p.session_id
                               AND m.sequence = p.message_sequence AND m.type = @user AND {}
                            WHERE p.session_id = @session AND p.run_id = t.run_id
                              AND p.turn_number = t.turn_number ORDER BY p.position LIMIT 1)
                END AS item
           FROM session_events c JOIN session_events t
             ON t.session_id = c.session_id AND t.run_id = c.run_id
            AND t.turn_number = c.turn_number AND t.type IN (@start, @steer)
            AND t.sequence > @after AND t.sequence < c.sequence AND {}
          WHERE c.session_id = @session AND c.sequence IN (SELECT value FROM json_each(@completed))
     )
     SELECT t.sequence, json_extract(e.payload, '$.message'), t.until_sequence, t.run_id
       FROM takes t JOIN session_events e ON e.session_id = @session AND e.type = @user
        AND json_extract(e.payload, '$.queueItemId') = t.item AND {}
      WHERE json_extract(e.payload, '$.origin') IS NULL AND e.sequence < t.sequence
        AND EXISTS (SELECT 1 FROM session_events a
                     WHERE a.session_id = @session AND a.type = @admitted AND a.run_id = t.run_id
                       AND json_extract(a.payload, '$.queueItemId') = t.item AND {}
                       AND json_extract(a.payload, '$.childRunId') IS NULL)
      ORDER BY t.sequence DESC LIMIT @limit",
        readable_event_sql("m"),
        readable_event_sql("t"),
        readable_event_sql("e"),
        readable_event_sql("a")
    )
});

static REPLIES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT e.joins_sequence IS NULL, {} FROM session_events e
      WHERE e.session_id = @session AND e.type = @agent AND {} AND e.sequence > @after
        AND e.run_id = @run AND e.content_payload IS NOT NULL
      ORDER BY e.sequence",
        stored_body_columns_sql("e"),
        readable_event_sql("e")
    )
});

fn has_quota(
    db: &Connection,
    providers: &ProviderRegistry,
    lead: &SessionLead,
    payer: &RegisteredAccount,
) -> rusqlite::Result<bool> {
    let Ok(driver) = providers.lookup(&payer.provider) else {
        return Ok(false);
    };
    let observer = driver.account_legs().observe_legs();
    let now = WireInstant::now().unix_millisecond();
    let windows = query_usage_windows(db, Some(&payer.provider), Some(&payer.account_id))?;
    Ok(!windows.iter().any(|window| {
        window.observed_credential_generation == payer.credential_generation
            && window.used_percent.get() >= 100.0
            && window
                .resets_at
                .as_ref()
                .is_none_or(|reset| reset.unix_millisecond() > now)
            && observer.as_ref().is_none_or(|legs| {
                legs.quota_applies(
                    window.limit_id.as_str(),
                    window.label.as_ref().map(FreeFormText::as_str),
                    lead.binding.model_id.as_str(),
                )
            })
    }))
}
