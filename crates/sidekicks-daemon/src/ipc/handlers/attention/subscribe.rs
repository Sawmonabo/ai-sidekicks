//! `attention.subscribe`: the attention projection, live. The first emission is the projection as
//! the request narrows it, read before the call is answered, and each later one the whole
//! projection again once its scope's change count moves; a slow reader is sent only the newest.
//! One desktop at a time posts banners. The bell and a login task are observers.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::attention::{
    AttentionProjection, AttentionSubscribe, AttentionSubscribeRequest, BannerDelivery,
};
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_ipc::registry::{
    CallOrigin, HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::{LatestValueFeed, LatestValueOutlet};
use sidekicks_session::attention::banner_launcher::LocalSubscriptionHold;
use sidekicks_session::attention::service::{AttentionService, AttentionServiceError};
use tokio::sync::watch;

/// Registers `attention.subscribe`, refusing a named session the daemon does not hold with
/// nothing left open.
pub(super) fn register_attention_subscribe(
    builder: &mut MethodRegistryBuilder,
    attention: Arc<AttentionService>,
) -> Result<(), RegistrationError> {
    builder.register_subscription::<AttentionSubscribe, _>(
        move |request: AttentionSubscribeRequest,
              context: HandlerContext,
              subscription_id: SubscriptionId| {
            let attention = Arc::clone(&attention);
            async move {
                // This machine's app following every entry posts the banners itself.
                let is_local_app = request.session_id.is_none()
                    && attention.is_this_machine(context.origin.local_device());
                let for_device = matches!(context.origin, CallOrigin::ForwardedDevice { .. });
                let feed = LatestValueFeed::open(|outlet| {
                    follow_projection(attention, request, is_local_app, for_device, outlet)
                })
                .await?;
                let feed: Box<dyn Feed<Emission = AttentionProjection>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

/// Sends the whole projection on change. A second desktop waits for the current poster to
/// disconnect. The login task hears that change too, including a pending entry racing a quit.
async fn follow_projection(
    attention: Arc<AttentionService>,
    request: AttentionSubscribeRequest,
    is_local_app: bool,
    for_device: bool,
    outlet: LatestValueOutlet<AttentionProjection>,
) -> Result<impl FnOnce() + Send, HandlerError> {
    let mut count = attention.follow(request.session_id);
    let mut reader = ProjectionReader {
        poster: is_local_app.then(|| attention.launcher().follow_poster()),
        elected: None,
        for_device,
        attention,
        request,
    };
    outlet.send(reader.read().await?);
    let following = tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = count.changed() => if changed.is_err() { return; },
                () = reader.poster_changed() => {}
            }
            match reader.read().await {
                Ok(projection) => outlet.send(projection),
                Err(failure) if failure.is_pool_closed() => return,
                Err(failure) => {
                    outlet.fail(failure.into());
                    return;
                }
            }
        }
    });
    Ok(move || following.abort())
}

struct ProjectionReader {
    for_device: bool,
    poster: Option<watch::Receiver<bool>>,
    elected: Option<(LocalSubscriptionHold, BannerDelivery)>,
    attention: Arc<AttentionService>,
    request: AttentionSubscribeRequest,
}

impl ProjectionReader {
    async fn poster_changed(&mut self) {
        if let Some(poster) = self.poster.as_mut() {
            poster
                .changed()
                .await
                .expect("the reader holds the launcher");
        } else {
            std::future::pending::<()>().await;
        }
    }

    async fn read(&mut self) -> Result<AttentionProjection, AttentionServiceError> {
        if let Some(poster) = self.poster.as_mut() {
            let is_held = *poster.borrow_and_update();
            if !is_held
                && self.request.banner_poster == Some(true)
                && self.elected.is_none()
                && let Some(hold) = self.attention.launcher().hold_local_subscription()
            {
                self.elected = Some((hold, self.attention.banner_delivery().await));
                poster.mark_unchanged();
            }
        }
        let mut projection = self.attention.read(&self.request, self.for_device).await?;
        projection.has_banner_poster = self.poster.as_ref().map(|poster| *poster.borrow());
        projection.banner_delivery = self.elected.as_ref().map(|(_, delivery)| *delivery);
        Ok(projection)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use sidekicks_contracts::attention::AttentionSubscribe;
    use sidekicks_contracts::machine::settings::MachineSettings;
    use sidekicks_contracts::method::Method as _;
    use sidekicks_contracts::trust_statement::DeviceId;
    use sidekicks_ipc::call_fixtures::{context, request};
    use sidekicks_ipc::presence::PresenceRegister;
    use sidekicks_ipc::registry::{CallOrigin, Dispatch as _, MethodRegistryBuilder, Reply};
    use sidekicks_platforms::WallClockTimer;
    use sidekicks_provider::driver::stand_in_providers::stand_in_descriptor_of;
    use sidekicks_session::attention::banner_launcher::counting_starter::CountingStarter;
    use sidekicks_session::attention::banner_launcher::{BannerLauncher, WindowlessAppStarter};
    use sidekicks_session::attention::service::{AttentionService, AttentionServiceDependencies};
    use sidekicks_session::attention::test_log::AttentionTestLog;
    use sidekicks_std::scheduler::Scheduler;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_workspace::machine_settings::FixedMachineSettings;
    use tokio::sync::watch;

    use super::register_attention_subscribe;

    const MACHINE_DEVICE: &str = "device-machine";
    // Long enough for an aborted follow to be dropped on a loaded machine.
    const WAIT: Duration = Duration::from_secs(10);

    // Only this machine's own subscription to every entry holds back the windowless start, and only
    // while it is attached. Killed by the device check dropped (both hold, or neither) and by the
    // hold outliving the detach (no start after it).
    #[tokio::test]
    async fn only_this_machines_whole_subscription_holds_back_the_windowless_start() {
        let log = AttentionTestLog::new().await;
        insert_session_row(
            &log.database.reader(),
            log.session_id.text().as_str(),
            None,
            None,
        );
        let run_id = log.run(None);
        log.append(log.run_state(run_id, "completed", 2, json!({})))
            .await;
        log.decide(&log.entry_of(run_id), Some("pending"), None);
        // A started app exits at once, so only a hold keeps the next start back.
        let starter = Arc::new(CountingStarter::exiting_at_once());
        let launcher = Arc::new(BannerLauncher::new(
            Arc::clone(&starter) as Arc<dyn WindowlessAppStarter>
        ));
        let attention = Arc::new(AttentionService::new(AttentionServiceDependencies {
            writer: Arc::clone(&log.writer),
            pool: Arc::clone(&log.pool),
            changes: log.changes.clone(),
            settings: Arc::new(FixedMachineSettings(MachineSettings::default())),
            presence: Arc::new(PresenceRegister::default()),
            launcher: Arc::clone(&launcher),
            machine_device_id: device(MACHINE_DEVICE),
            scheduler: Arc::new(Scheduler::start(
                Arc::new(WallClockTimer::new().expect("the wall-clock timer is made")),
                None,
                watch::channel(0).1,
            )),
            find_descriptor: Arc::new(stand_in_descriptor_of),
        }));
        let mut builder = MethodRegistryBuilder::new();
        register_attention_subscribe(&mut builder, attention)
            .expect("the subscribe method registers");
        let registry = builder.freeze();
        let subscribe = |origin| {
            let mut call_context = context(1);
            call_context.origin = origin;
            registry.dispatch(
                request(
                    AttentionSubscribe::DESCRIPTOR.method,
                    Some(&json!({"bannerPoster": true})),
                ),
                call_context,
            )
        };

        let Ok(Reply::Subscription { feed: phone, .. }) = subscribe(CallOrigin::ForwardedDevice {
            device_id: device("device-phone"),
            channel_key: [0; 32],
        })
        .await
        else {
            panic!("another device's whole subscription answers a subscription");
        };
        launcher.request_start();
        assert_eq!(
            starter.starts(),
            1,
            "another device's subscription holds nothing back"
        );
        drop(phone);
        // The first start's exit is ready, so once its task runs no start is in flight.
        tokio::task::yield_now().await;

        let Ok(Reply::Subscription { feed: local, .. }) =
            subscribe(CallOrigin::Local(Some(device(MACHINE_DEVICE)))).await
        else {
            panic!("this machine's whole subscription answers a subscription");
        };
        launcher.request_start();
        assert_eq!(
            starter.starts(),
            1,
            "this machine's subscription holds the start back"
        );

        drop(local);
        // The detach aborts the follow, whose hold drops once the runtime drops the task.
        tokio::time::timeout(WAIT, async {
            while starter.starts() < 2 {
                launcher.request_start();
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the start goes ahead once this machine's subscription detaches");
    }

    fn device(id: &str) -> DeviceId {
        DeviceId::new(id.to_owned()).expect("a test device id")
    }
}
