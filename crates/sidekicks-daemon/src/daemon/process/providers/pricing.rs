//! The pricing at the daemon's start: the held price list and the repricing of held requests,
//! opened and registered on the drivers' ports once the owners behind them stand, and their tasks
//! started once the recovery pass has run, each ending with the work's stop: the list's fetch,
//! the repricing, and the follow of the account notices that wake the repricing.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use reqwest::Url;
use sidekicks_agent::tools::listener::ToolServerListener;
use sidekicks_contracts::provider::account::record::ProviderAccountNotification;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::WallClock;
use sidekicks_provider::account::registry::publication::AccountUpdate;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::pricing::BoxedError;
use sidekicks_provider::pricing::held::{HeldRequestRepricing, HeldRequestRepricingDependencies};
use sidekicks_provider::pricing::quote::quote_call;
use sidekicks_provider::pricing::receiver::{TelemetryReceiver, TelemetryTarget};
use sidekicks_provider::pricing::store::{HeldPriceList, PriceListConfig};
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_std::retry::waits::RETRY_WAITS;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{closed_word, text_column, unsigned_integer_column};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::daemon::process::method_inputs::error::MethodInputsError;
use crate::daemon::process::providers::Providers;
use crate::orchestration::budget_accountant::limits::LimitChanges;
use crate::price_list_seed::price_list_seed;

/// The public model price list, read from its main branch: the one list requests are priced from.
const PRICE_LIST_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

/// The held list's folder in the data folder.
pub(crate) const PRICE_LIST_FOLDER_NAME: &str = "price-list";

/// Registers the target before any service starts or rejoins, so its launch uses this port.
pub(crate) fn register_telemetry_target(
    providers: &Providers,
    port: u16,
) -> Result<(), PortRegistrationError> {
    providers
        .ports
        .telemetry_target
        .register(Arc::new(TelemetryTarget::new(port, Arc::default())))
}

/// Mounts the readers with the same bearer registry that admitted each process's launch.
pub(crate) fn mount_telemetry(
    listener: &mut ToolServerListener,
    providers: &ProviderRegistry,
    ports: &DriverPorts,
) -> Result<(), PortRegistrationError> {
    let target = ports.telemetry_target.require_port()?;
    let readers = providers
        .drivers()
        .filter_map(|(provider, driver)| {
            driver
                .telemetry_export_reader()
                .map(|reader| (provider.clone(), reader))
        })
        .collect();
    let messages = Arc::clone(ports.raw_provider_messages.require_port()?);
    listener.mount(
        TelemetryReceiver::new(Arc::clone(target.bearers()), readers, messages).into_router(),
    );
    Ok(())
}

/// What the pricing's build takes from the steps before it.
pub(crate) struct PricingStart<'a> {
    /// Enforces spend changes when a held call acquires a price.
    pub(crate) limits: Arc<LimitChanges>,
    /// The drivers, whose pricers the repricing calls, and the ports the pricing registers on.
    pub(crate) providers: &'a Providers,
    /// The one read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The one database writer.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The program's one scheduler, whose timer arms each next fetch.
    pub(crate) scheduler: Arc<Scheduler>,
    /// The wall clock the scheduler runs on.
    pub(crate) clock: Arc<dyn WallClock>,
    /// The daemon's data folder, which holds the list's folder.
    pub(crate) data_folder: &'a Path,
    /// The daemon's start in the stored form, as the live projection writes it on each row.
    pub(crate) daemon_started_at: WireInstant,
    /// The account notices, subscribed before the repricing's start pass so no change during the
    /// pass is missed.
    pub(crate) account_notices: broadcast::Receiver<AccountUpdate>,
}

/// The held price list and the repricing, registered on the drivers' ports and not yet started.
pub(crate) struct Pricing {
    calls: CallPrices,
    price_list: Arc<HeldPriceList>,
    repricing: Arc<HeldRequestRepricing>,
    account_notices: broadcast::Receiver<AccountUpdate>,
}

/// The pricing's running tasks, which the work's stop ends and the daemon's stop waits out.
pub(crate) struct PricingTasks {
    fetch: Option<JoinHandle<()>>,
    repricing: JoinHandle<()>,
    calls: JoinHandle<()>,
    account_notices: JoinHandle<()>,
}

/// Opens the held price list with no model in use yet, which the repricing's start pass, the
/// drivers' marks and the model list fill, builds the repricing over every registered driver's
/// pricer, and registers both on the drivers' ports. Fails when the accounts reader or the usage
/// record is not registered yet, or when either port is registered already.
pub(crate) async fn build_pricing(start: PricingStart<'_>) -> Result<Pricing, MethodInputsError> {
    let PricingStart {
        limits,
        providers,
        reads,
        writer,
        scheduler,
        clock,
        data_folder,
        daemon_started_at,
        account_notices,
    } = start;
    let ports = &providers.ports;
    let provider_accounts = Arc::clone(ports.provider_accounts.require_port()?);
    let usage = Arc::clone(ports.usage.require_port()?);
    let price_list = HeldPriceList::open(
        PriceListConfig {
            folder: data_folder.join(PRICE_LIST_FOLDER_NAME),
            url: Url::parse(PRICE_LIST_URL).expect("the price list's address parses"),
            seed: price_list_seed,
        },
        scheduler,
        clock,
        HashSet::new(),
    )
    .await;
    let pricers = providers
        .registry
        .drivers()
        .filter_map(|(provider, driver)| {
            driver
                .request_pricer()
                .map(|pricer| (provider.clone(), pricer))
        })
        .collect();
    let calls = CallPrices {
        limits,
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        drivers: Arc::clone(&providers.registry),
    };
    let repricing = HeldRequestRepricing::new(HeldRequestRepricingDependencies {
        reads,
        writer,
        price_list: Arc::clone(&price_list),
        provider_accounts,
        usage,
        pricers,
        daemon_started_at,
    });
    ports.price_list.register(Arc::clone(&price_list))?;
    ports.request_held.register(Arc::clone(&repricing) as _)?;
    Ok(Pricing {
        calls,
        price_list,
        repricing,
        account_notices,
    })
}

impl Pricing {
    /// Starts repricing and follows account notices until `stop`. When `fetch_price_list` is set,
    /// also starts the price list fetch right away.
    pub(crate) fn start(self, stop: &CancellationToken, fetch_price_list: bool) -> PricingTasks {
        PricingTasks {
            fetch: fetch_price_list.then(|| self.price_list.start(stop.clone())),
            repricing: self.repricing.start(stop.clone()),
            calls: tokio::spawn(self.calls.follow(self.price_list, stop.clone())),
            account_notices: tokio::spawn(follow_account_notices(
                self.repricing,
                self.account_notices,
                stop.clone(),
            )),
        }
    }
}

impl PricingTasks {
    /// Each task by name, for the stop to wait out once the work's stop ends them.
    pub(crate) fn named_tasks(self) -> impl Iterator<Item = (&'static str, JoinHandle<()>)> {
        self.fetch
            .into_iter()
            .map(|task| ("price list fetch", task))
            .chain([
                ("held requests' repricing", self.repricing),
                ("voice call prices", self.calls),
                ("repricing's account notices", self.account_notices),
            ])
    }
}

// Wakes the repricing for each account a notice changed or removed, and for every held account
// when notices were missed, until the broadcast closes or `stop`.
async fn follow_account_notices(
    repricing: Arc<HeldRequestRepricing>,
    mut notices: broadcast::Receiver<AccountUpdate>,
    stop: CancellationToken,
) {
    loop {
        let Some(notice) = stop.run_until_cancelled(notices.recv()).await else {
            return;
        };
        match notice.map(AccountUpdate::into_notification) {
            Ok(Some(ProviderAccountNotification::AccountChanged { account })) => {
                repricing.account_changed(account.account_id());
            }
            Ok(Some(ProviderAccountNotification::AccountRemoved { account_id })) => {
                repricing.account_changed(&account_id);
            }
            Ok(Some(
                ProviderAccountNotification::SignInCodeRequested { .. }
                | ProviderAccountNotification::SignInCompleted { .. }
                | ProviderAccountNotification::UsageWindowUpdated { .. },
            )) => {}
            Ok(None) | Err(RecvError::Lagged(_)) => repricing.recheck_held_accounts(),
            Err(RecvError::Closed) => return,
        }
    }
}

// Voice models can first acquire a duration price from the list or a new driver release.
struct CallPrices {
    limits: Arc<LimitChanges>,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    drivers: Arc<ProviderRegistry>,
}

impl CallPrices {
    async fn follow(self, prices: Arc<HeldPriceList>, stop: CancellationToken) {
        let mut table = prices.subscribe();
        let mut retries = RETRY_WAITS.into_iter();
        loop {
            let Some(result) = stop.run_until_cancelled(self.fill(&prices)).await else {
                return;
            };
            match result {
                Ok(waiting) => {
                    prices.set_calls_held(waiting);
                    retries = RETRY_WAITS.into_iter();
                }
                Err(error) => {
                    prices.set_calls_held(true);
                    if let Some(wait) = retries.next() {
                        if stop
                            .run_until_cancelled(tokio::time::sleep(wait))
                            .await
                            .is_none()
                        {
                            return;
                        }
                        continue;
                    }
                    tracing::warn!(
                        error = error.as_ref() as &dyn std::error::Error,
                        "unpriced voice calls could not be read or updated"
                    );
                }
            }
            tokio::select! {
                ()=stop.cancelled()=>return,
                ()=prices.wait_for_unpriced_call()=>{},
                changed=table.changed()=>if changed.is_err(){return},
            }
        }
    }

    // Only empty prices are filled. Once a figure has appeared on a receipt it is permanent.
    async fn fill(&self, prices: &HeldPriceList) -> Result<bool, BoxedError> {
        let mut after = 0_i64;
        let mut waiting = false;
        loop {
            let calls = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    let mut statement = reader.prepare(
                        "SELECT call_id, provider_name, model, elapsed_ms, session_id
                     FROM session_voice_calls
                     WHERE call_id>? AND usd_micros IS NULL AND model IS NOT NULL
                     ORDER BY call_id LIMIT 64",
                    )?;
                    Ok::<_, BoxedError>(
                        statement
                            .query_map([after], |row| {
                                let provider: ProviderId = text_column(row, 1, closed_word)?;
                                Ok((
                                    row.get::<_, i64>(0)?,
                                    provider,
                                    row.get::<_, String>(2)?,
                                    unsigned_integer_column(row, 3)?,
                                    text_column(row, 4, |id| SessionId::new(&id))?,
                                ))
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?,
                    )
                })
                .await?;
            let Some((last, ..)) = calls.last() else {
                return Ok(waiting);
            };
            after = *last;
            let models: Vec<&str> = calls
                .iter()
                .map(|(_, _, model, _, _)| model.as_str())
                .collect();
            if !prices.mark_in_use(&models).await {
                return Err("could not read the held rates for voice calls".into());
            }
            let table = prices.table();
            let mut writes = Vec::new();
            let mut sessions = HashSet::new();
            for (id, provider, model, elapsed, session) in calls {
                let per_minute = self
                    .drivers
                    .drivers()
                    .find(|(id, _)| **id == provider)
                    .and_then(|(_, driver)| driver.voice_call())
                    .and_then(|leg| leg.minute_rate(&model));
                let Some(cost) = quote_call(&table, &model, per_minute, elapsed) else {
                    waiting = true;
                    continue;
                };
                sessions.insert(session);
                writes.push(WriteStatement {
                    sql: Cow::Borrowed(
                        "UPDATE session_voice_calls SET usd_micros=?1
                         WHERE call_id=?2 AND session_id=?3 AND usd_micros IS NULL",
                    ),
                    bindings: StatementBindings::Positional(vec![
                        i64::from(cost.0).into(),
                        id.into(),
                        session.text().as_str().to_owned().into(),
                    ]),
                    expected_row_count: None,
                });
            }
            if !writes.is_empty() {
                self.writer
                    .write_then(writes, self.limits.voice_commit(sessions))
                    .await?;
            }
        }
    }
}
