//! Submission of one declaration, preserving any write-only members the edit keeps.

use std::error::Error;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::{McpRequestText, McpServerConfigInput};
use sidekicks_contracts::mcp::server::requests::{
    McpServerMutationResponse, McpServerUpsertRequest,
};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::mcp_server::write::{
    McpSecretMembers, McpServerEntry, McpServerObservedEntry, McpServerWrite, McpWriteFailureWords,
};
use tokio_util::sync::CancellationToken;

use super::{
    McpMutationService, McpMutationStart, McpOperation, McpReceiptOperation, before_digest,
    bindings_of, observe_before, response_of,
};
use crate::binding::store::McpBindingKey;
use crate::errors::McpRefusal;
use crate::mutation::preflight::{McpMutationCheck, check_mutation};
use crate::mutation::receipts::{McpIntentReceipt, McpReceiptDigest, McpReceiptKey};
use crate::mutation::write_refusal::mcp_refusal_of_write;

impl McpMutationService {
    /// Adds `request`'s binding to its provider's config or changes its declaration, answering the
    /// row as it then stands. Refuses as the receipt key or the receipts cannot be used, as the
    /// key was spent on another request, as the declaration fails its checks, and as the provider
    /// refuses or cannot be read.
    pub async fn upsert(
        &self,
        request: McpServerUpsertRequest,
        cancellation: CancellationToken,
    ) -> Result<McpServerMutationResponse, HandlerError> {
        let binding = request.binding();
        let writable = request.writable_binding();
        let (idempotency_key, config, keep_env, keep_headers, keep_url, has_secret_args) =
            match &request {
                McpServerUpsertRequest::User {
                    client_idempotency_key,
                    config,
                    keep_env,
                    keep_headers,
                    keep_url,
                    has_secret_args,
                    ..
                }
                | McpServerUpsertRequest::Project {
                    client_idempotency_key,
                    config,
                    keep_env,
                    keep_headers,
                    keep_url,
                    has_secret_args,
                    ..
                }
                | McpServerUpsertRequest::Local {
                    client_idempotency_key,
                    config,
                    keep_env,
                    keep_headers,
                    keep_url,
                    has_secret_args,
                    ..
                } => (
                    client_idempotency_key,
                    config,
                    keep_env.as_deref(),
                    keep_headers.as_deref(),
                    keep_url.unwrap_or(false),
                    *has_secret_args,
                ),
            };
        let operation = McpOperation::Upsert;
        let admission = match self
            .start(
                McpReceiptOperation::Mutation(operation),
                cancellation,
                idempotency_key,
                &request,
                &binding,
            )
            .await?
        {
            McpMutationStart::Answered(answer) => return response_of(answer),
            McpMutationStart::Fresh(admission) => admission,
        };
        let read = self.parts.read_declarations(&binding, &admission).await?;
        if let Some(declaration) = read
            .declarations
            .iter()
            .find(|candidate| candidate.binding == binding)
        {
            crate::binding::check_policy(
                &binding,
                &declaration.kept_out_by,
                crate::binding::declared_root(&binding).as_ref(),
                None,
            )?;
        }
        let descriptor = self.parts.descriptor(&binding);
        let check = McpMutationCheck::Upsert {
            binding: &writable,
            config,
        };
        check_mutation(
            &check,
            descriptor,
            &bindings_of(&read.declarations),
            &read.unread,
        )?;
        let driver = self.parts.driver(&binding)?;
        let before = observe_before(driver, &binding, &admission).await?;
        let mut entry = driver
            .compose_mcp_server(&writable, config, &before)
            .map_err(|refusal| mcp_refusal_of_write(&binding, refusal, &before))?;
        if keep_env.is_some() || keep_headers.is_some() || keep_url {
            let McpServerObservedEntry::Present(previous) = &before.entry else {
                return Err(missing_secret().into());
            };
            entry = retain_secrets(
                &entry,
                previous,
                config,
                &driver.mcp_secret_members(),
                keep_env,
                keep_headers,
                keep_url,
            )?;
        }
        let key = McpBindingKey::of(&binding);
        let after_digest = digest_entry(&admission.receipt_key, idempotency_key, &key, &entry)?;
        let intent = McpIntentReceipt {
            idempotency_key: idempotency_key.clone(),
            operation: operation.method().to_owned(),
            selection_digest: None,
            before_digest: before_digest(
                &admission.receipt_key,
                idempotency_key,
                &key,
                &before,
                &binding,
            )?,
            binding: key,
            request_digest: admission.request_digest,
            after_digest: Some(after_digest),
            wanted_enabled: None,
            project_root: None,
            tool_change: None,
            has_secret_args: match config {
                McpServerConfigInput::Stdio { args: None, .. } => None,
                McpServerConfigInput::Stdio {
                    args: Some(Some(_)),
                    ..
                } => Some(has_secret_args.unwrap_or(false)),
                McpServerConfigInput::Stdio {
                    args: Some(None), ..
                }
                | McpServerConfigInput::Http { .. }
                | McpServerConfigInput::Sse { .. } => Some(false),
            },
        };
        let write = McpServerWrite::Upsert {
            binding: writable,
            entry,
        };
        let answer = self
            .parts
            .write_and_settle(operation, driver, intent, &admission, write, before)
            .await?;
        response_of(answer)
    }
}

/// Digests a write's final declaration, refusing a value the receipt cannot compare.
pub(super) fn digest_entry(
    receipt_key: &McpReceiptKey,
    idempotency_key: &ClientUuid,
    key: &McpBindingKey,
    entry: &McpServerEntry,
) -> Result<McpReceiptDigest, McpRefusal> {
    receipt_key
        .digest_declaration(idempotency_key, key, entry.members())
        .map_err(|error| {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a composed MCP entry has no canonical form"
            );
            McpRefusal::ServerConfigInvalid {
                reason: McpWriteFailureWords::service("the declaration has no canonical form"),
            }
        })
}

fn missing_secret() -> McpRefusal {
    McpRefusal::ServerConfigInvalid {
        reason: McpWriteFailureWords::service(
            "A saved server setting changed. Read the server again before editing it.",
        ),
    }
}

fn retain_secrets(
    entry: &McpServerEntry,
    previous: &McpServerEntry,
    config: &McpServerConfigInput,
    keys: &McpSecretMembers,
    env: Option<&[McpRequestText]>,
    headers: Option<&[McpRequestText]>,
    keep_url: bool,
) -> Result<McpServerEntry, McpRefusal> {
    let mut members = entry.members().clone();
    let prior = previous.members();
    if matches!(config, McpServerConfigInput::Stdio { .. }) {
        if keep_url || headers.is_some_and(|values| !values.is_empty()) {
            return Err(missing_secret());
        }
        if let Some(env) = env {
            let inherited = keys
                .inherited_env
                .and_then(|name| prior.get(name))
                .and_then(Value::as_array);
            let mut retained = Vec::new();
            for name in env {
                if let Some(value) = inherited.and_then(|vars| {
                    vars.iter().find(|value| {
                        value
                            .as_str()
                            .or_else(|| value.get("name").and_then(Value::as_str))
                            == Some(name.as_str())
                    })
                }) {
                    retained.push(value.clone());
                    if prior
                        .get(keys.env)
                        .and_then(|values| values.get(name.as_str()))
                        .is_none()
                    {
                        continue;
                    }
                }
                retain_value(&mut members, prior, keys.env, name)?;
            }
            if let Some(key) = keys.inherited_env
                && inherited.is_some()
            {
                if matches!(
                    config,
                    McpServerConfigInput::Stdio {
                        env_vars: Some(_),
                        ..
                    }
                ) {
                    retained.extend(
                        members
                            .get(key)
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .cloned(),
                    );
                }
                if retained.is_empty() {
                    members.remove(key);
                } else {
                    members.insert(key.to_owned(), Value::Array(retained));
                }
            }
        }
    } else {
        if env.is_some_and(|values| !values.is_empty()) {
            return Err(missing_secret());
        }
        if keep_url {
            members.insert(
                keys.url.to_owned(),
                prior.get(keys.url).ok_or_else(missing_secret)?.clone(),
            );
        }
        for name in headers.unwrap_or_default() {
            retain_value(&mut members, prior, keys.headers, name)?;
        }
    }
    Ok(McpServerEntry::from_members(members))
}

fn retain_value(
    members: &mut Map<String, Value>,
    prior: &Map<String, Value>,
    key: &str,
    name: &McpRequestText,
) -> Result<(), McpRefusal> {
    let saved = prior
        .get(key)
        .and_then(|values| values.get(name.as_str()))
        .ok_or_else(missing_secret)?;
    members
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(missing_secret)?
        .insert(name.as_str().to_owned(), saved.clone());
    Ok(())
}
