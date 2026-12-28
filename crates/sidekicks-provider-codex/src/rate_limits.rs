//! The account's rate-limit readings as the daemon records them: a complete read at each start and
//! reconnect of a service, kept as the service's readings at its answer's place among the pushes,
//! and each window whose reading changed, read or pushed, handed to the usage record as the quota
//! windows of the account the service ran on as the reading arrived, in arrival order, which the
//! record stamps with the account's credential generation.

use std::collections::HashMap;
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::SystemTime;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::Value;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::methods::{ProviderUsageReset, ProviderUsageResets};
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::observer::UsageReadGate;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::run_host::{
    LowerCreditModel, LowerCreditModelOffer, RunHost, RunHostError,
};
use sidekicks_provider::port::usage_sink::{
    PreparedQuota, ProviderQuotaWindow, QuotaCoverage, QuotaCredential, QuotaFiling, QuotaReport,
    UsageSink,
};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{ACCOUNT_RATE_LIMITS_READ_METHOD, GetAccountRateLimitsParams};
use crate::auth_status::{
    CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account_state, read_codex_auth_mode,
};
use crate::capabilities::{LOWER_CREDIT_MODEL, RESERVE_MODEL, read_usage_model};
use crate::config_read::OPENAI_PROVIDER_ID;
use crate::delivery::frames::CodexTurnMove;
use crate::service::command::catalog::{CatalogCredential, CatalogLogin};
use crate::service::supervisor::CodexService;
use crate::session::calls::{SettledTurnSelection, call_codex_session};
use crate::session::errors::CodexError;
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexRequests,
};
use crate::usage_limit_signal::{
    CodexRateLimitObservation, codex_epoch_seconds_to_wire_instant,
    observe_codex_rate_limit_windows, read_codex_epoch_seconds,
};

mod answers;
pub(crate) mod live;
mod notice;
pub(crate) mod reading;

/// Sequence read dispatches and push receipts across connection readers. A filing
/// task may run long after another service has replaced that account's windows.
pub(crate) fn next_quota_order() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Offer a lower-credit model after the lead rests. The engine checks the run and dismissals
/// before issuing any request, off the session's task so another turn need never wait for it.
pub(crate) fn offer_lower_credit_model(
    record: &CodexSessionRecord,
    ended: &CodexTurnMove,
    engine: &Arc<dyn RunHost>,
) {
    let service = &record.service;
    let account = &record.provider_account_id;
    if record.thread_settings.agent.is_some()
        || record.needs_turn_repair()
        || matches!(
            record.thread_settings.model.as_str(),
            LOWER_CREDIT_MODEL | RESERVE_MODEL
        )
    {
        return;
    }
    let Some((login, banner)) = service.lower_credit_login(account, &record.thread_settings.model)
    else {
        return;
    };
    if !uses_openai_quota(service, &record.thread_id)
        || service.account_timeline().uses_plan(account) == Some(false)
    {
        return;
    }
    let Some(selection) = record.settled_selection().filter(|selection| {
        selection.turn_id == ended.turn_id && selection.binding_id == ended.binding_id
    }) else {
        return;
    };
    let Ok(current_model) = ProviderToken::new(selection.model.clone()) else {
        return;
    };
    let Ok(connection) = service.connection() else {
        return;
    };
    let Ok(catalog) = CatalogLogin::capture(service, &connection) else {
        return;
    };
    let lookup = Arc::new(LowerCreditLookup {
        service: Arc::clone(service),
        connection,
        account: account.clone(),
        thread_id: record.thread_id.clone(),
        selection,
        banner: banner.clone(),
        login,
        catalog,
    });
    let guard = Arc::clone(&lookup);
    let inbound = record.inbound.clone();
    let offer = LowerCreditModelOffer {
        session_id: record.session_id,
        run_id: ended.run_id,
        binding_id: ended.binding_id.clone(),
        provider_account_id: account.clone(),
        current_model,
        banner,
        is_current: Arc::new(move || guard.is_current()),
        lookup: Box::pin(async move { lookup.read(inbound).await }),
    };
    let engine = Arc::clone(engine);
    service.dependencies().tasks.spawn(async move {
        if let Err(error) = engine.offer_lower_credit_model(offer).await {
            tracing::debug!(
                error = &*error as &(dyn std::error::Error + 'static),
                "could not offer a lower-credit Codex model"
            );
        }
    });
}

fn uses_openai_quota(service: &CodexService, thread_id: &str) -> bool {
    service.is_serving()
        && !service.is_coming_back()
        && (!service.uses_handed_login() || service.dependencies().switching.held_login().is_none())
        && service.thread_model_provider(thread_id).as_deref() == Some(OPENAI_PROVIDER_ID)
}

// A model change needs the same first-party subscription and visible catalog row as
// the original suggestion. A payer change during account/read cancels the lookup.
async fn current_lower_credit_model(
    requests: CodexRequests<'_>,
    current: impl Fn() -> bool,
) -> Result<Option<(ProviderModel, ProviderToken)>, DriverError> {
    if !current() {
        return Ok(None);
    }
    let (CodexAccountReading::SignedIn { kind, .. }, Some(true)) =
        read_codex_account_state(requests, CODEX_ACCOUNT_READ_TIMEOUT).await?
    else {
        return Ok(None);
    };
    if read_codex_auth_mode(&kind) != ProviderAuthMode::OauthSubscription || !current() {
        return Ok(None);
    }
    read_usage_model(requests, &[LOWER_CREDIT_MODEL], false, None).await
}

// Everything needed to rule out a stale answer, even after another turn on this same service.
struct LowerCreditLookup {
    service: Arc<CodexService>,
    connection: Arc<CodexAppServerConnection>,
    account: ProviderAccountId,
    thread_id: String,
    selection: SettledTurnSelection,
    login: Arc<CancellationToken>,
    banner: Option<sidekicks_contracts::release_manifest::Sha256Hex>,
    catalog: CatalogLogin,
}

impl LowerCreditLookup {
    fn is_current(&self) -> bool {
        !self.login.is_cancelled()
            && !self.catalog.payment.is_cancelled()
            && uses_openai_quota(&self.service, &self.thread_id)
            && self
                .service
                .serves_account_on(&self.account, &self.connection)
            && self
                .service
                .lower_credit_login(&self.account, &self.selection.model)
                .is_some_and(|(current, banner)| {
                    Arc::ptr_eq(&current, &self.login) && banner == self.banner
                })
    }

    async fn read(
        &self,
        inbound: CodexSessionInboundSender,
    ) -> Result<Option<LowerCreditModel>, RunHostError> {
        let service = &self.service;
        if !self.is_current() {
            return Ok(None);
        }
        let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
        let credential_generation = timeout_at(
            deadline,
            self.catalog
                .verified_generation(service, &self.account, Some(&self.login)),
        )
        .await??;
        // The writer checks this login and the shared deadline before each send. Once queued,
        // let it finish flushing even if the offer loses its payer or expires in the meantime.
        let target = self
            .catalog
            .read_selected(service, &self.connection, deadline, async |requests| {
                current_lower_credit_model(requests, || self.is_current()).await
            })
            .await?;
        let Some((model, default_effort)) = target else {
            return Ok(None);
        };
        if Instant::now() >= deadline || !self.is_current() {
            return Ok(None);
        }
        let current = timeout_at(
            deadline,
            call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id: None,
                reply,
            }),
        )
        .await??;
        self.catalog.verify(service)?;
        if current.needs_repair
            || current.is_turn_in_flight
            || current.thread_id != self.thread_id
            || current.provider_account_id != self.account
            || current.settled_selection.as_ref() != Some(&self.selection)
            || !Arc::ptr_eq(&current.service, service)
            || !Arc::ptr_eq(&current.connection?, &self.connection)
            || !self.is_current()
        {
            return Ok(None);
        }
        Ok(Some(LowerCreditModel {
            credential_generation,
            model_id: model.native_id().clone(),
            display_name: model.name,
            default_effort,
        }))
    }
}

/// Reads an account's rate-limit readings and records the windows that moved. A clone records
/// through the same memory of what was recorded, so a window one clone recorded is not recorded
/// again by another.
#[derive(Clone)]
pub(crate) struct CodexRateLimitFiling {
    /// The usage record, which takes each account's quota windows.
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    /// What was last recorded, shared by every clone. Never held across an await.
    filed: Arc<Mutex<FiledRateLimits>>,
    /// Held per account through each recording, shared by every clone.
    filings: Arc<KeyedLock<ProviderAccountId>>,
}

// The last recorded windows and their original order on all services for this payer.
#[derive(Default)]
struct FiledRateLimits {
    accounts: HashMap<ProviderAccountId, FiledAccountLimits>,
    is_unfiled_reading_logged: bool,
    gate: Option<UsageReadGate>,
}

// Identical numbers on a replacement credential are still a new reading.
#[derive(Default)]
struct FiledAccountLimits {
    credential: Weak<CatalogCredential>,
    windows: Vec<FiledWindow>,
    // A complete reply retires every older slot, including ones it omitted.
    boundary: u64,
    // Only the observer owns this receipt. A timed-out read leaves no live login.
    whole: Weak<OnceLock<WholeRead>>,
}

// The observer preserves the order of the returned windows through preparation.
// Its transient service and any other holder of this login may already have left.
struct WholeRead {
    credential: Arc<CatalogCredential>,
    sent: u64,
    orders: Vec<u64>,
    ordinary_allowed: Option<SystemTime>,
}

#[derive(Clone)]
struct FiledWindow {
    window: ProviderQuotaWindow,
    order: u64,
}

impl FiledRateLimits {
    fn for_login(
        &mut self,
        account: ProviderAccountId,
        login: Weak<CatalogCredential>,
    ) -> &mut FiledAccountLimits {
        let entry = self.accounts.entry(account).or_default();
        if !entry.credential.ptr_eq(&login) {
            entry.credential = login;
            entry.windows.clear();
            entry.boundary = 0;
        }
        entry
    }
}

impl QuotaFiling for CodexRateLimitFiling {
    fn watch_reads(&self, gate: UsageReadGate) {
        lock(&self.filed).gate = Some(gate);
    }

    fn requires_usage_permission(&self) -> bool {
        true
    }

    fn track_read(&self, account: &ProviderAccountId) -> Arc<dyn Send + Sync> {
        let receipt = Arc::new(OnceLock::new());
        lock(&self.filed)
            .accounts
            .entry(account.clone())
            .or_default()
            .whole = Arc::downgrade(&receipt);
        receipt
    }

    fn prepare(
        &self,
        account: ProviderAccountId,
        observed_generation: CredentialGeneration,
        windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, PreparedQuota<'_>> {
        async move {
            let hold = self.filings.acquire(account.clone()).await;
            let mut accepted = Vec::new();
            let mut sent = None;
            let mut grant = None;
            if let Some(prior) = lock(&self.filed).accounts.get_mut(&account)
                && let Some(receipt) = prior.whole.upgrade()
                && let Some(whole) = receipt.get()
                && prior.credential.ptr_eq(&Arc::downgrade(&whole.credential))
                && whole.credential.matches_generation(observed_generation)
            {
                sent = Some(whole.sent);
                if let Some(at) = whole.ordinary_allowed {
                    grant = Some((Arc::clone(&whole.credential), at));
                }
                accepted.extend(
                    windows
                        .iter()
                        .cloned()
                        .zip(whole.orders.iter().copied())
                        .map(|(window, order)| FiledWindow { window, order }),
                );
                for pushed in prior.windows.iter().filter(|row| row.order > whole.sent) {
                    if let Some(row) = accepted
                        .iter_mut()
                        .find(|row| same_window(&row.window, &pushed.window))
                    {
                        if pushed.order > row.order {
                            row.clone_from(pushed);
                        }
                    } else {
                        accepted.push(pushed.clone());
                    }
                }
            }
            PreparedQuota {
                windows: if sent.is_some() {
                    accepted.iter().map(|row| row.window.clone()).collect()
                } else {
                    windows
                },
                recorded: Box::new(move || {
                    if let Some(sent) = sent
                        && let Some(prior) = lock(&self.filed).accounts.get_mut(&account)
                    {
                        prior.windows = accepted;
                        prior.boundary = sent;
                    }
                    if let (Some(ticket), Some((login, at))) = (sent, grant) {
                        self.record_permission(&account, &login, ticket, at);
                    }
                    drop(hold);
                }),
            }
        }
        .boxed()
    }
}

// Use the projection key, including the fallback label for a window without a length.
fn same_window(left: &ProviderQuotaWindow, right: &ProviderQuotaWindow) -> bool {
    left.limit_id == right.limit_id
        && left.window_mins == right.window_mins
        && (left.window_mins.is_some() || left.label == right.label)
}

/// What one whole read of an account's rate limits answered: every window it named, the plan its
/// reply named, and its reset credits.
pub(crate) struct CodexRateLimitRead {
    /// Every window the reply named, the account's whole set.
    pub(crate) windows: Vec<ProviderQuotaWindow>,
    /// The plan the reply named, in Codex's own word.
    pub(crate) plan: Option<String>,
    /// The limit resets the account can redeem, `None` where the reply carried no count.
    pub(crate) reset_credits: Option<ProviderUsageResets>,
}

// The reset-credit details cost Codex a second lookup the rows never carry.
fn rate_limit_params(thread_id: Option<String>) -> GetAccountRateLimitsParams {
    GetAccountRateLimitsParams {
        exclude_reset_credit_details: Some(true),
        supports_luna_reserve: None,
        thread_id,
    }
}

/// Codex can omit the workspace. An explicit mismatch must not replace either
/// the selected sign-in's windows or its count.
pub(crate) fn matches_workspace(reply: &Value, workspace: Option<&str>) -> bool {
    match (workspace, reply.get("accountId")) {
        (Some(expected), Some(actual)) if !actual.is_null() => actual.as_str() == Some(expected),
        _ => true,
    }
}

// A count can exceed a capped detail list. No synthetic credit is redeemable:
// only a specific available reset has an identifier a confirmation can name.
fn read_reset_credits(summary: &Value) -> Option<ProviderUsageResets> {
    let available_count = u32::try_from(summary.get("availableCount")?.as_u64()?).ok()?;
    let credits = summary
        .get("credits")
        .and_then(Value::as_array)
        .map(|rows| {
            let mut available: Vec<_> = rows
                .iter()
                .filter_map(|row| {
                    if row["status"] != "available" {
                        return None;
                    }
                    let credit_id = FreeFormText::new(row["id"].as_str()?.to_owned()).ok()?;
                    let title = row["title"]
                        .as_str()
                        .and_then(|title| FreeFormText::new(title.trim().to_owned()).ok());
                    let expires_at = match row.get("expiresAt") {
                        Some(Value::Null) => Some(None),
                        Some(raw) => raw
                            .as_f64()
                            .and_then(codex_epoch_seconds_to_wire_instant)
                            .map(Some),
                        None => None,
                    };
                    Some(ProviderUsageReset {
                        credit_id,
                        title,
                        expires_at,
                    })
                })
                .collect();
            available.sort_by_key(|credit| {
                credit
                    .expires_at
                    .as_ref()
                    .and_then(Option::as_ref)
                    .and_then(WireInstant::timestamp)
                    .unwrap_or(jiff::Timestamp::MAX)
            });
            available.truncate(available_count as usize);
            available
        });
    Some(ProviderUsageResets {
        available_count,
        credits,
    })
}

impl CodexRateLimitFiling {
    /// A filing into the usage record `usage` registers, having recorded nothing yet.
    pub(crate) fn new(usage: Arc<PortRegistration<Arc<dyn UsageSink>>>) -> Self {
        Self {
            usage,
            filed: Arc::default(),
            filings: Arc::new(KeyedLock::new()),
        }
    }

    /// Reads the account's rate limits whole on `service`, keeps them as its readings at the
    /// answer's place among the service's frames, files the windows that moved and answers what
    /// the reply said. Fails as the read fails, the readings then left as they were.
    pub(crate) async fn read(
        &self,
        service: &CodexService,
    ) -> Result<CodexRateLimitRead, CodexError> {
        let connection = service.connection()?;
        let account = service.provider_account_id();
        let current = || {
            if service.provider_account_id() == account
                && service
                    .connection()
                    .is_ok_and(|dial| Arc::ptr_eq(&dial, &connection))
            {
                Ok(())
            } else {
                Err(CodexError::Transport {
                    detail: "The Codex usage login changed.".to_owned(),
                    cause: None,
                })
            }
        };
        self.read_for_account(
            service,
            CodexRequests::checked(&connection, &current),
            None,
            false,
        )
        .await
    }

    /// Request the separate credit lookup only for the person's explicit list.
    /// Fails as the ordinary read does.
    pub(crate) async fn read_for_account(
        &self,
        service: &CodexService,
        requests: CodexRequests<'_>,
        workspace: Option<&str>,
        credit_details: bool,
    ) -> Result<CodexRateLimitRead, CodexError> {
        let (ticket, read) = self
            .supplementary(service, async || {
                Self::request(service, requests, workspace, credit_details).await
            })
            .await?;
        self.file(service, Some(ticket)).await;
        Ok(read)
    }

    /// Take only this request's accepted snapshot with the pushes the reader laid
    /// over it. A missing set remains unanswered. The observer credits the complete
    /// set only after storage succeeds. Fails on a lost ticket or provider error.
    pub(crate) async fn read_whole(
        &self,
        service: &CodexService,
        registered: &RegisteredAccount,
        workspace: Option<&str>,
    ) -> Result<CodexRateLimitRead, CodexError> {
        let superseded = || CodexError::Transport {
            detail: "The Codex usage reading was superseded.".to_owned(),
            cause: None,
        };
        let connection = service.connection()?;
        let account = &registered.account_id;
        if service.provider_account_id().as_ref() != Some(account) {
            return Err(superseded());
        }
        let receipt = lock(&self.filed)
            .accounts
            .get(account)
            .and_then(|prior| prior.whole.upgrade());
        let (ticket, mut read) =
            Self::request(service, (&connection).into(), workspace, false).await?;
        if read.windows.is_empty() {
            return Ok(read);
        }
        let reading = service.rate_limit_reading();
        if reading.provider_account_id.as_ref() != Some(account)
            || reading.applied != Some(ticket)
            || service.uses_handed_login()
                && !reading
                    .credential
                    .as_ref()
                    .is_some_and(|login| login.owns_reading(service, account))
        {
            return Err(superseded());
        }
        let (windows, orders) = compose_codex_quota_windows(&reading.observation)
            .map(|(window, secondary)| {
                let order = reading.window_order(&window.limit_id, secondary);
                (window, order)
            })
            .unzip();
        read.windows = windows;
        if let Some(receipt) = receipt {
            let _hold = self.filings.acquire(account.clone()).await;
            let credential = reading.credential.ok_or_else(superseded)?;
            if !credential.available(service, account)
                || !credential.matches_generation(registered.credential_generation)
            {
                return Err(superseded());
            }
            let mut filed = lock(&self.filed);
            if !filed
                .accounts
                .get(account)
                .is_some_and(|prior| prior.whole.ptr_eq(&Arc::downgrade(&receipt)))
            {
                return Err(superseded());
            }
            let login = Arc::downgrade(&credential);
            if receipt
                .set(WholeRead {
                    credential,
                    sent: ticket,
                    orders,
                    ordinary_allowed: reading.ordinary_allowed,
                })
                .is_err()
            {
                return Err(superseded());
            }
            filed.for_login(account.clone(), login);
        }
        Ok(read)
    }

    async fn send(
        service: &CodexService,
        requests: CodexRequests<'_>,
        workspace: Option<&str>,
        params: GetAccountRateLimitsParams,
    ) -> Result<(u64, Value), CodexError> {
        let (order, hook) = service.rate_limit_read_hook(workspace.map(str::to_owned));
        let reply = requests
            .on_queued(&|| order.queued())?
            .request_ordered(ACCOUNT_RATE_LIMITS_READ_METHOD, &params, hook)
            .await?;
        let ticket = order.ticket().ok_or_else(|| CodexError::Transport {
            detail: "The Codex usage reply has no matching dispatch.".to_owned(),
            cause: None,
        })?;
        Ok((ticket, reading::decode_reply(reply.get())?))
    }

    // Sends the read on `service` and reads its reply, keeping its readings at the answer's place.
    async fn request(
        service: &CodexService,
        requests: CodexRequests<'_>,
        workspace: Option<&str>,
        credit_details: bool,
    ) -> Result<(u64, CodexRateLimitRead), CodexError> {
        let mut params = rate_limit_params(None);
        if credit_details {
            params.exclude_reset_credit_details = None;
        }
        let (ticket, reply) = Self::send(service, requests, workspace, params).await?;
        if !matches_workspace(&reply, workspace) {
            return Err(CodexError::Transport {
                detail: "The Codex usage reading belongs to another workspace.".to_owned(),
                cause: None,
            });
        }
        let observation = observe_codex_rate_limit_windows(&reply);
        let read = CodexRateLimitRead {
            windows: compose_codex_quota_windows(&observation)
                .map(|(window, _)| window)
                .collect(),
            plan: reply
                .get("rateLimits")
                .and_then(|snapshot| snapshot.get("planType"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            reset_credits: reply
                .get("rateLimitResetCredits")
                .and_then(read_reset_credits),
        };
        Ok((ticket, read))
    }

    fn record_permission(
        &self,
        account: &ProviderAccountId,
        login: &Arc<CatalogCredential>,
        ticket: u64,
        at: SystemTime,
    ) {
        let gate = lock(&self.filed).gate.clone();
        if let (Some(gate), Some(generation)) = (gate, login.generation()) {
            let login = Arc::clone(login);
            gate.allow_ordinary_usage(
                account,
                generation,
                at,
                Box::new(move || login.admits_ordinary_usage(ticket)),
            );
        }
    }

    /// File the windows of this authenticated read, or only the slots actually pushed
    /// when there is no read ticket. A failed write leaves them eligible for another report.
    pub(crate) async fn file(&self, service: &CodexService, ticket: Option<u64>) {
        let Some(provider_account_id) = service.provider_account_id() else {
            if !mem::replace(&mut lock(&self.filed).is_unfiled_reading_logged, true) {
                tracing::debug!(
                    "the codex service's rate limits name no account, so no usage row is filed"
                );
            }
            return;
        };
        let Some(usage) = self.usage.port() else {
            return;
        };
        // Held through the recording, so a reading one clone is recording is not recorded again
        // by another, and one taken earlier is not recorded after it.
        let filing = self.filings.acquire(provider_account_id.clone()).await;
        let Some(reading) = service.take_rate_limit_filing(&provider_account_id, ticket) else {
            return;
        };
        let Some(credential) = reading
            .credential
            .as_ref()
            .filter(|login| login.owns_reading(service, &provider_account_id))
        else {
            return;
        };
        let login = Arc::downgrade(credential);
        let mut changed = Vec::new();
        let mut confirmed = Vec::new();
        {
            let mut filed = lock(&self.filed);
            let prior = filed.for_login(provider_account_id.clone(), login.clone());
            for (window, secondary) in compose_codex_quota_windows(&reading.observation) {
                let order = reading.window_order(&window.limit_id, secondary);
                if order <= prior.boundary {
                    continue;
                }
                if let Some(row) = prior
                    .windows
                    .iter_mut()
                    .find(|row| same_window(&row.window, &window))
                {
                    if row.order >= order {
                        continue;
                    }
                    if row.window == window {
                        // A newer identical push still survives an outstanding whole read.
                        row.order = order;
                        confirmed.push(window);
                        continue;
                    }
                }
                changed.push(FiledWindow { window, order });
            }
        }
        if changed.is_empty() && confirmed.is_empty() {
            return;
        }
        let source = Arc::clone(credential);
        let recorded = if changed.is_empty() {
            Ok(())
        } else {
            usage
                .record_quota_windows(
                    DESCRIPTOR.provider_id(),
                    provider_account_id.clone(),
                    QuotaReport {
                        credential: QuotaCredential::Login(Box::new(move |generation| {
                            source.matches_generation(generation)
                        })),
                        coverage: QuotaCoverage::Sparse,
                        windows: changed.iter().map(|row| row.window.clone()).collect(),
                    },
                )
                .await
        };
        if let Err(error) = &recorded {
            tracing::warn!(
                error = &**error as &(dyn std::error::Error + 'static),
                "the codex account's rate limits could not be recorded"
            );
        }
        // A service may already have switched after a successful filing. The original
        // login still owns that order on the other services using this account.
        if recorded.is_ok() && credential.available(service, &provider_account_id) {
            let gate = {
                let mut filed = lock(&self.filed);
                let prior = filed.for_login(provider_account_id.clone(), login);
                for update in changed {
                    prior
                        .windows
                        .retain(|row| !same_window(&row.window, &update.window));
                    prior.windows.push(update);
                }
                filed.gate.clone()
            };
            let grant = ticket.zip(reading.ordinary_allowed);
            if let Some((ticket, at)) = grant {
                self.record_permission(&provider_account_id, credential, ticket, at);
            }
            if (grant.is_some() || !confirmed.is_empty())
                && let (Some(gate), Some(generation)) = (gate, credential.generation())
            {
                gate.confirm(&provider_account_id, generation, confirmed);
                drop(filing);
                gate.publish_confirmation(&provider_account_id, generation)
                    .await;
            }
        }
    }
}

// The label Codex's own app draws a window by when the window names no length, by its slot.
const CODEX_PRIMARY_WINDOW_LABEL: &str = "Usage";
const CODEX_SECONDARY_WINDOW_LABEL: &str = "Secondary usage";

// One window per reading that names its share used; `resetsAt` in seconds, as Codex sends it. A
// window with no length is named by its slot's label instead, never given a length the plan
// suggests.
fn compose_codex_quota_windows(
    observation: &CodexRateLimitObservation,
) -> impl Iterator<Item = (ProviderQuotaWindow, bool)> {
    observation
        .windows()
        .filter_map(|(limit_id, is_secondary, window)| {
            let window_mins = window.get("windowDurationMins").and_then(Value::as_i64);
            let label = match (window_mins, is_secondary) {
                (Some(_), _) => observation.model_alias(limit_id).map(str::to_owned),
                (None, false) => Some(CODEX_PRIMARY_WINDOW_LABEL.to_owned()),
                (None, true) => Some(CODEX_SECONDARY_WINDOW_LABEL.to_owned()),
            };
            Some((
                ProviderQuotaWindow {
                    limit_id: limit_id.to_owned(),
                    window_mins,
                    label,
                    used_percent: window.get("usedPercent").and_then(Value::as_f64)?,
                    resets_at: window
                        .get("resetsAt")
                        .and_then(Value::as_f64)
                        .and_then(read_codex_epoch_seconds),
                },
                is_secondary,
            ))
        })
}
