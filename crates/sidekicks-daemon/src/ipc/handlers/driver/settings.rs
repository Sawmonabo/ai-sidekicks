//! The same whole sections back the initial list and each subscription. The feed holds only
//! the last section per driver and reads again on settings, account or capability changes.

use std::collections::BTreeSet;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::{BoxFuture, try_join_all};
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::machine::settings::{
    MachineSettings, ProviderCommandPathValues, ProviderKnobValues, ProviderSettingValues,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::provider::account::record::ProviderAccountNotification;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{
    ProviderBuiltInTool, ProviderList, ProviderListResponse, ProviderPlaceReading,
    ProviderPlanWord, ProviderSection, ProviderSettingsResponse, ProviderSubscribe,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::installation::read_native_installation;
use sidekicks_session::readings::context::{ContextReadings, ProviderCompactionStops};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{OnceCell, broadcast, watch};

use super::{DriverMethodReadError, DriverMethodSources, declaration_text};
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::ipc::handlers::provider_account::notifications::ProviderAccountNotifications;

#[derive(PartialEq, Eq)]
struct SectionSettings {
    rows: ProviderSettingValues,
    paths: ProviderCommandPathValues,
    knobs: ProviderKnobValues,
}

impl From<&MachineSettings> for SectionSettings {
    fn from(settings: &MachineSettings) -> Self {
        Self {
            rows: settings.provider_settings.clone(),
            paths: settings.provider_command_paths.clone(),
            knobs: settings.provider_knobs.clone(),
        }
    }
}

struct SectionFeed {
    sources: Arc<DriverMethodSources>,
    settings: watch::Receiver<MachineSettings>,
    capabilities: watch::Receiver<()>,
    accounts: broadcast::Receiver<ProviderAccountNotification>,
    stops: watch::Receiver<ProviderCompactionStops>,
    inputs: SectionSettings,
    sent: Vec<ProviderSection>,
    next: usize,
}

/// Registers the provider list and its live sections. Fails the start on a duplicate method.
pub(crate) fn register_provider_settings(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<DriverMethodSources>,
    file: &Arc<MachineSettingsFile>,
    publisher: &Arc<ProviderAccountNotifications>,
    readings: &ContextReadings,
) -> Result<(), RegistrationError> {
    let listing = Arc::clone(sources);
    let reading = Arc::clone(file);
    let bounds = readings.watch_provider_stops();
    registry.register::<ProviderList, _>(move |_: EmptyPayload, _context: HandlerContext| {
        let sources = Arc::clone(&listing);
        let file = Arc::clone(&reading);
        let stops = bounds.clone();
        async move {
            let inputs = SectionSettings::from(&file.read().await?.settings);
            let providers = try_join_all(
                sources
                    .providers
                    .drivers()
                    .map(|(id, _)| read_section(&sources, &inputs, &stops, id)),
            )
            .await?;
            Ok(ProviderListResponse {
                providers,
                stopped_distributions: None,
            })
        }
        .boxed()
    })?;

    let sources = Arc::clone(sources);
    let file = Arc::clone(file);
    let publisher = Arc::clone(publisher);
    let stops = readings.watch_provider_stops();
    // One file watcher for all clients, including clients that reconnect.
    let watcher = Arc::new(OnceCell::new());
    registry.register_subscription::<ProviderSubscribe, _>(
        move |_: EmptyPayload, _context: HandlerContext, subscription_id: SubscriptionId| {
            let sources = Arc::clone(&sources);
            let file = Arc::clone(&file);
            let watcher = Arc::clone(&watcher);
            let capabilities = sources.providers.watch_capabilities();
            let accounts = publisher.subscribe();
            let mut stops = stops.clone();
            stops.mark_unchanged();
            async move {
                let mut settings = watcher.get_or_try_init(|| file.watch()).await?.clone();
                let inputs = SectionSettings::from(&*settings.borrow_and_update());
                let feed: Box<dyn Feed<Emission = ProviderSettingsResponse>> =
                    Box::new(SectionFeed {
                        sources,
                        settings,
                        capabilities,
                        accounts,
                        stops,
                        inputs,
                        sent: Vec::new(),
                        next: 0,
                    });
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl Feed for SectionFeed {
    type Emission = ProviderSettingsResponse;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            loop {
                while let Some((id, _)) = self.sources.providers.drivers().nth(self.next) {
                    let section =
                        read_section(&self.sources, &self.inputs, &self.stops, id).await?;
                    let index = self.next;
                    self.next += 1;
                    if self.sent.get(index) == Some(&section) {
                        continue;
                    }
                    if index == self.sent.len() {
                        self.sent.push(section.clone());
                    } else {
                        self.sent[index] = section.clone();
                    }
                    return Ok(Some(ProviderSettingsResponse {
                        settings: section,
                        stopped_distributions: None,
                    }));
                }
                tokio::select! {
                    change = self.settings.changed() => {
                        if change.is_err() {
                            return Ok(None);
                        }
                        let inputs = SectionSettings::from(&*self.settings.borrow_and_update());
                        if self.inputs == inputs {
                            continue;
                        }
                        self.inputs = inputs;
                    }
                    change = self.capabilities.changed() => {
                        if change.is_err() {
                            return Ok(None);
                        }
                    }
                    change = self.stops.changed() => {
                        if change.is_err() {
                            return Ok(None);
                        }
                    }
                    notification = self.accounts.recv() => match notification {
                        Ok(ProviderAccountNotification::AccountChanged { .. }
                            | ProviderAccountNotification::AccountRemoved { .. })
                        | Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => return Ok(None),
                        Ok(_) => continue,
                    }
                }
                self.next = 0;
            }
        }
        .boxed()
    }
}

async fn read_section(
    sources: &DriverMethodSources,
    inputs: &SectionSettings,
    stops: &watch::Receiver<ProviderCompactionStops>,
    id: &ProviderId,
) -> Result<ProviderSection, HandlerError> {
    let driver = sources.providers.lookup(id)?;
    let descriptor = sources.providers.descriptor(id)?;
    let provider = id.clone();
    let installation = sources
        .pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, DriverMethodReadError> {
                Ok(read_native_installation(reader, &provider)?)
            },
        )
        .await?;
    let (installation, checked_at) = installation.unzip();
    let command_path = inputs
        .paths
        .as_map()
        .get(id)
        .and_then(|paths| paths.as_slice().iter().find(|path| path.place.is_none()))
        .map(|path| path.path.clone());
    let place = ProviderPlaceReading {
        place: None,
        installation,
        command_path,
        checked_at,
    };
    let knobs = inputs.knobs.knobs_of(id);
    let values = inputs.rows.as_map().get(id).cloned().unwrap_or_default();
    let (rows, options) = tokio::try_join!(driver.read_rows(values), driver.session_options())?;
    let supports = |flag| {
        sources
            .providers
            .supports(id, flag)
            .map(Option::unwrap_or_default)
    };
    let plan_words = descriptor
        .plan_words
        .iter()
        .map(|&(plan, word)| ProviderPlanWord {
            plan: FreeFormText::new(plan.to_owned()).expect("a declared plan id fits"),
            word: declaration_text(word),
        })
        .collect();
    let built_in_tools = descriptor
        .built_in_tools
        .iter()
        .map(|&(name, label)| ProviderBuiltInTool {
            name: FreeFormText::new(name.to_owned()).expect("a declared tool name fits"),
            label: declaration_text(label),
        })
        .collect();
    let names = descriptor
        .app_set_environment_names()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|name| FreeFormText::new(name.to_owned()).expect("a declared environment name fits"))
        .collect();
    Ok(ProviderSection {
        provider: id.clone(),
        name: declaration_text(descriptor.name),
        command_word: declaration_text(descriptor.command_word()),
        settings_file_word: declaration_text(descriptor.settings_file_word),
        plan_words: UniqueList::new(plan_words).expect("the driver declares distinct plan ids"),
        built_in_tools: UniqueList::new(built_in_tools)
            .expect("the driver declares distinct tools"),
        app_set_environment_names: UniqueList::new(names).expect("the set holds distinct names"),
        mcp: descriptor.mcp_declaration(),
        skill_name_max_length: descriptor.skill_name_max_length.and_then(SafeInt::new),
        voice_kinds: UniqueList::new(descriptor.voice_kinds.to_vec())
            .expect("the driver declares distinct voice kinds"),
        output_speed_levels: descriptor
            .static_output_speed_levels(supports(DriverCapabilityFlag::OutputSpeed)?),
        places: UniqueList::new(vec![place]).expect("one native place"),
        available_for_new_sessions: knobs.is_available_for_new_sessions(),
        helpers_at_once: knobs.helpers_at_once_limit(),
        helper_depth: descriptor.offers_helper_depth.then(|| knobs.helper_depth()),
        can_move_command_to_background: supports(DriverCapabilityFlag::CommandBackground)?,
        can_move_helper_to_background: supports(DriverCapabilityFlag::HelperBackground)?,
        can_compact_context: supports(DriverCapabilityFlag::ContextCompaction)?,
        auto_compact_percent: stops.borrow().bound_for(id, knobs.auto_compact_percent),
        rows: UniqueList::new(rows).expect("the driver declares distinct rows"),
        session_options: UniqueList::new(options).expect("the driver declares distinct options"),
    })
}
