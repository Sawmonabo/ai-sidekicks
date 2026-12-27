//! A new run on an existing process carries the original conversation even if a later
//! provider repair replaces its native handle. A fresh opening never takes this path.

use std::borrow::Cow;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{
    CreateRuntimeBindingInput, PROVIDER_ACCOUNT_MEMBER, RuntimeBinding, RuntimeBindingStore,
    RuntimeBindingStoreError, compose_binding_insert,
};

impl RuntimeBindingStore {
    /// Record a new run on the selected leg. Refuse both writes together if the handle or
    /// payer moved before publication, or if the new binding cannot be written.
    pub async fn continue_run(
        &self,
        input: CreateRuntimeBindingInput,
        predecessor: &RuntimeBindingId,
    ) -> Result<RuntimeBinding, RuntimeBindingStoreError> {
        let (insert, binding) = compose_binding_insert(input)?;
        let inherit = WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE runtime_bindings AS child
                    SET conversation_origin = coalesce(parent.conversation_origin, parent.id)
                   FROM runtime_bindings AS parent
                  WHERE child.id = @child AND parent.id = @parent
                    AND child.provider_name = parent.provider_name
                    AND child.resume_handle = parent.resume_handle
                    AND json_extract(child.spawn_config, @payer) = json_extract(parent.spawn_config, @payer)",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@child", binding.id.as_str()),
                text_binding("@parent", predecessor.as_str()),
                text_binding("@payer", &format!("$.{PROVIDER_ACCOUNT_MEMBER}")),
            ]),
            expected_row_count: Some(1),
        };
        self.writer.write(vec![insert, inherit]).await?;
        Ok(binding)
    }
}
