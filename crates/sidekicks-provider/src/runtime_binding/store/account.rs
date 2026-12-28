//! Read the binding's previous payer in the same write that moves it and its riders.

use std::borrow::Cow;

use rusqlite::types::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::ownership::writable_statement;

use super::{
    PROVIDER_ACCOUNT_MEMBER, RuntimeBindingStore, RuntimeBindingStoreError, set_spawn_config_member,
};

const PREVIOUS_ACCOUNT_SQL: &str = "
    SELECT CASE WHEN json_type(spawn_config, @member) = 'text'
                THEN json_extract(spawn_config, @member) END
      FROM runtime_bindings WHERE id = @id";

/// The explicit bindings a session moves together. The first binding supplies the prior payer.
#[derive(Clone)]
pub struct RuntimeBindingMove {
    /// The first binding to move.
    pub binding_id: RuntimeBindingId,
    // Other distinct bindings in order of adoption.
    additional: Vec<RuntimeBindingId>,
    /// A hand-back requires the refused payer or the destination. A bridge can have already
    /// restored its own binding before its lead restores the same row.
    pub required_payer: Option<ProviderAccountId>,
}

impl From<RuntimeBindingId> for RuntimeBindingMove {
    fn from(binding_id: RuntimeBindingId) -> Self {
        Self {
            binding_id,
            additional: Vec::new(),
            required_payer: None,
        }
    }
}

impl RuntimeBindingMove {
    /// Include a currently adopted binding if it differs from the ones already named.
    pub fn include(&mut self, id: RuntimeBindingId) {
        if id != self.binding_id && !self.additional.contains(&id) {
            self.additional.push(id);
        }
    }

    /// The explicit bindings in the order named.
    pub fn ids(&self) -> impl Iterator<Item = &RuntimeBindingId> {
        std::iter::once(&self.binding_id).chain(&self.additional)
    }
}

impl RuntimeBindingStore {
    /// Move all explicit bindings and their riders, returning the first binding's prior payer.
    /// Session-backed writers check local ownership in this transaction, including unnamed
    /// moves on a shared service. A refusal or a missing binding leaves all rows intact.
    pub async fn move_account(
        &self,
        session: Option<SessionId>,
        bindings: &RuntimeBindingMove,
        riders: &[RuntimeBindingId],
        provider_account_id: &ProviderAccountId,
    ) -> Result<Option<ProviderAccountId>, RuntimeBindingStoreError> {
        let id = &bindings.binding_id;
        let mut statements = Vec::with_capacity(2 + bindings.additional.len() + riders.len());
        statements.push(WriteStatement {
            sql: Cow::Borrowed(PREVIOUS_ACCOUNT_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", id.as_str()),
                text_binding("@member", &format!("$.{PROVIDER_ACCOUNT_MEMBER}")),
            ]),
            expected_row_count: None,
        });
        let expected = bindings
            .required_payer
            .as_ref()
            .map(ProviderAccountId::as_str);
        for binding in bindings.ids().chain(riders) {
            let mut update = set_spawn_config_member(
                binding,
                PROVIDER_ACCOUNT_MEMBER,
                provider_account_id.as_str(),
                expected,
            );
            update.expected_row_count = Some(1);
            statements.push(update);
        }
        if let Some(session) = session {
            statements.push(writable_statement(session));
        }
        let results = match self.writer.write(statements).await {
            Ok(results) => results,
            Err(error) if expected.is_none() && error.refused_statement_index() == Some(1) => {
                return Err(RuntimeBindingStoreError::NoRowToWrite {
                    binding_id: id.clone(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        // The write has committed. An unreadable old id cannot turn it into a failed move.
        let prior = results
            .first()
            .and_then(|result| result.rows.first())
            .and_then(|row| row.first());
        Ok(match prior {
            Some(Value::Text(id)) => ProviderAccountId::new(id.clone()),
            _ => None,
        })
    }
}
