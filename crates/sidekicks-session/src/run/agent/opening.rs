//! The session's original controls. Activation fixes the level and mode. The first
//! conversation can supply choices the session's creation event could not know.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::declaration::{ProviderOptionSetting, ProviderOptionSettings};
use sidekicks_contracts::provider::driver::methods::SessionComposerStart;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::ObservedBinding;
use sidekicks_provider::driver::session_control::ResolvedModel;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, optional_text_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use super::{SELECT_LEAD_AGENT_SQL, SessionLead};
use crate::create::session_lead;

// Keep only the values, never a provider's live report, reasons or catalog. A choice
// that replaces a pending preview before the first conversation leaves it unconfirmed.
#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpeningControls {
    #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
    preview: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<ProviderToken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    larger_window: Option<SafeInt<1>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<ProviderToken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_speed: Option<ProviderToken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<ProviderOptionSettings>,
}

/// Settle the provider's model once, with its first binding. Changes made before
/// opening cannot retroactively supply the original effort, speed or options.
pub fn record_opening(
    session_id: &SessionId,
    lead: &SessionLead,
    resolved: Option<&ResolvedModel>,
    observed: ObservedBinding,
) -> Option<WriteStatement> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "UPDATE session_create_requests
                SET provider_model_pending = CASE WHEN provider_model_pending = 1 THEN 0 END,
                    opening_controls = CASE WHEN EXISTS (
                        SELECT 1 FROM session_events AS changed
                         WHERE changed.session_id = ?1 AND changed.type = '{changed}'
                           AND json_extract(changed.payload, '$.agentId') = ?2
                    ) THEN json_remove(?3, '$.effort', '$.outputSpeed', '$.options') ELSE ?3 END
              WHERE session_id = ?1 AND ?2 = ({})
                AND opening_controls IS NULL AND provider_model_pending IS ?4",
            *SELECT_LEAD_AGENT_SQL,
            changed = SessionEventType::AgentProviderBindingChanged.as_str()
        )
    });
    let binding = &lead.binding;
    let speed = observed
        .output_speed
        .and_then(|report| match report.effective {
            Some(level) => Some(level.id),
            None => ProviderToken::new(report.declared.as_str().to_owned()).ok(),
        });
    let options = observed
        .options
        .into_iter()
        .flatten()
        .filter(|row| row.is_available)
        .map(|row| ProviderOptionSetting {
            id: row.id,
            value: row.value,
        })
        .filter(|row| {
            !binding
                .options
                .as_ref()
                .is_some_and(|choices| choices.as_slice().contains(row))
        })
        .collect();
    let values = OpeningControls {
        preview: false,
        model_id: resolved.map(|model| model.model_id.clone()),
        larger_window: resolved.and_then(|model| model.larger_window),
        effort: observed
            .effort
            .filter(|level| Some(level) != binding.effort.as_ref()),
        output_speed: speed.filter(|id| Some(id) != binding.output_speed.as_ref()),
        options: ProviderOptionSettings::new(options),
    };
    if resolved.is_none()
        && values.effort.is_none()
        && values.output_speed.is_none()
        && values.options.is_none()
    {
        return None;
    }
    Some(WriteStatement {
        sql: Cow::Borrowed(&SQL),
        bindings: StatementBindings::Positional(vec![
            session_id.to_string().into(),
            lead.agent_id.to_string().into(),
            serde_json::to_string(&values)
                .expect("opening choices serialize as JSON")
                .into(),
            resolved.map(|_| 1_i64).into(),
        ]),
        expected_row_count: resolved.map(|_| 1),
    })
}

/// Read the preview guard and original composer values in one session snapshot.
/// Fails on unreadable stored choices. A missing creation record supplies no baseline.
pub fn read_composer_start(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
    read_bound: i64,
) -> rusqlite::Result<(bool, Option<SessionComposerStart>)> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT request.provider_model_pending, COALESCE(request.opening_level, request.permission_level),
                    request.session_mode, json_extract(born.payload, '$.mainAgent.binding'),
                    request.opening_controls
               FROM session_create_requests AS request
               JOIN session_events AS born ON born.session_id = request.session_id
              WHERE request.session_id = @session_id AND born.type = '{created}'
                AND json_extract(born.payload, '$.mainAgent.agentId') = @agent_id
                AND {}",
            readable_event_sql("born"),
            created = SessionEventType::SessionCreated.as_str(),
        )
    });
    Ok(reader
        .prepare_cached(&SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@agent_id": agent_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| {
                let pending = row.get::<_, Option<bool>>(0)?.unwrap_or_default();
                let (Some(permission_level), Some(session_mode)) = (
                    optional_text_column(row, 1, closed_word)?,
                    optional_text_column(row, 2, closed_word)?,
                ) else {
                    return Ok((pending, None));
                };
                let binding: AgentProviderBinding = text_column(row, 3, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                let mut lead = session_lead(&binding);
                let opening: OpeningControls = optional_text_column(row, 4, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?
                .unwrap_or_default();
                if let Some(model) = opening.model_id {
                    lead.model_id = model;
                    lead.larger_window = opening.larger_window;
                }
                lead.effort = opening.effort.or(lead.effort);
                lead.output_speed = opening.output_speed.or(lead.output_speed);
                if let Some(options) = opening.options {
                    let mut merged: Vec<_> = options.into_iter().collect();
                    for setting in lead.options.into_iter().flatten() {
                        if !merged.iter().any(|row| row.id == setting.id) {
                            merged.push(setting);
                        }
                    }
                    lead.options = ProviderOptionSettings::new(merged);
                }
                Ok((
                    pending,
                    Some(SessionComposerStart {
                        lead,
                        model_confirmed: !pending && !opening.preview,
                        permission_level,
                        session_mode,
                    }),
                ))
            },
        )
        .optional()?
        .unwrap_or_default())
}
