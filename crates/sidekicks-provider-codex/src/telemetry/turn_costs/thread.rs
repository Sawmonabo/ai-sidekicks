//! Codex's status read is cumulative. Require agreement on tokens as well as a stable
//! positive difference: a new token group can arrive while the old total is still visible.

use serde::Deserialize;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::pricing::BoxedError;
use tokio::time::Instant;

use super::{
    BillingKey, CODEX_EXPORT_HAND_OFF_DEPTH, Candidate, Evidence, SETTLE, StoredTurn, Worker,
};
use crate::app_server_protocol::{ACCOUNT_USAGE_READ_METHOD, GetAccountTokenUsageParams};
use crate::auth_status::CODEX_ACCOUNT_READ_TIMEOUT;
use crate::session::errors::CodexError;
use crate::transport::connection::{read_codex_object, unreadable_reply};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    thread_usage: Option<ThreadUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadUsage {
    thread_id: String,
    estimated_usage_usd_micros: Option<u64>,
    native_usage_usd_micros: Option<u64>,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    total_tokens: Option<u64>,
}

// Reuse a method-availability answer only within one page and the same account and session.
pub(super) type UsageSupport =
    std::collections::HashMap<(ProviderAccountId, Option<SessionId>), bool>;

impl Worker {
    pub(super) async fn check(
        &mut self,
        key: &BillingKey,
        support: &mut UsageSupport,
    ) -> Result<(), BoxedError> {
        let Some((charge, estimate)) = self.outstanding(key, None).await? else {
            return Ok(());
        };
        let previous = self.candidates.remove(key);
        let coverage = self.coverage(key).await?.filter(|coverage| {
            coverage.turn_tokens > 0 && (estimate.is_some() || coverage.committed.is_some())
        });
        let account = &charge.row.provider_account_id;
        let scope = (account.clone(), charge.session);
        // An ambiguous cumulative total still permits ordinary pricing if the service
        // explicitly says the operation is unsupported.
        match support.get(&scope) {
            Some(false) => return self.use_list(key).await,
            Some(true) if coverage.is_none() => return Ok(()),
            _ => {}
        }
        let Some(registry) = self.registry.upgrade() else {
            return Ok(());
        };
        let guest = match charge.session {
            Some(session) => registry.session_guest(session, account).await?,
            None => registry.preferred_guest(Some(account)).await?,
        };
        let reply = registry
            .read_on_account_home(account, guest.as_ref(), |service| async move {
                let connection = service.connection()?;
                let params = GetAccountTokenUsageParams {
                    thread_id: Some(key.thread_id.as_str().to_owned()),
                };
                let reply = connection
                    .request_within(
                        ACCOUNT_USAGE_READ_METHOD,
                        &params,
                        CODEX_ACCOUNT_READ_TIMEOUT,
                    )
                    .await?;
                read_codex_object::<Reply>(reply.get())
                    .ok_or_else(|| unreadable_reply(ACCOUNT_USAGE_READ_METHOD))
            })
            .await;
        let usage = match reply {
            Ok(reply) => {
                support.insert(scope, true);
                reply.thread_usage
            }
            Err(CodexError::ProviderRequest {
                code: -32601,
                method,
                ..
            }) if method == ACCOUNT_USAGE_READ_METHOD => {
                support.insert(scope, false);
                return self.use_list(key).await;
            }
            Err(error) => return Err(error.into()),
        };
        let Some(coverage) = coverage else {
            return Ok(());
        };
        let Some(usage) = usage.filter(|usage| usage.thread_id == key.thread_id.as_str()) else {
            return Ok(());
        };
        let tokens = usage
            .groups
            .iter()
            .try_fold(0_u64, |sum, group| sum.checked_add(group.total_tokens?));
        if tokens != Some(coverage.tokens) {
            return Ok(());
        }
        // Each reading must cover the whole thread. For a direct export, only the named turn
        // needs to stay unchanged between readings. Later turns can run on another account.
        let (cost, evidence) = if let Some(cost) = estimate {
            (
                cost,
                Evidence::Turn {
                    tokens: coverage.turn_tokens,
                },
            )
        } else {
            let cumulative = if charge.native {
                usage.native_usage_usd_micros
            } else {
                usage.estimated_usage_usd_micros
            };
            let Some(committed) = coverage.committed else {
                return Ok(());
            };
            let Some(cost) = cumulative
                .and_then(|total| total.checked_sub(committed))
                .filter(|difference| *difference > 0)
                .and_then(SafeInt::new)
                .map(UsdMicros)
            else {
                return Ok(());
            };
            (cost, Evidence::Thread(coverage))
        };
        if let Some(prior) = previous
            && prior.cost == cost
            && prior.evidence == evidence
            && prior.charge == charge
        {
            if prior.observed.elapsed() < SETTLE {
                self.candidates.insert(key.clone(), prior);
            } else if let Some(current) = self.coverage(key).await?
                && evidence.agrees(&current)
                && let Some(StoredTurn::Pending(current)) = self.charge(key).await?
                && current == charge
            {
                self.commit(charge, cost).await?;
                self.early.remove(key);
            }
        } else if self.candidates.len() < CODEX_EXPORT_HAND_OFF_DEPTH {
            self.candidates.insert(
                key.clone(),
                Candidate {
                    observed: Instant::now(),
                    cost,
                    evidence,
                    charge,
                },
            );
        } else {
            tracing::warn!("the thread charge will need another reading");
        }
        Ok(())
    }
}
