//! Local skill queries and mutations, with one latest whole list per subscriber.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_agent::skill::SkillLibrary;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::skill::{
    SkillAvailabilityUpdate, SkillCallFormRead, SkillCreate, SkillFileRead, SkillList,
    SkillRecordDiscard, SkillRecordReattach, SkillScan, SkillSubscribe, SkillUpdate,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::latest_value::watch_changes;

/// Registers the library's verbs once, failing if any is already registered.
pub(crate) fn register_skill_methods(
    registry: &mut MethodRegistryBuilder,
    skills: &Arc<SkillLibrary>,
) -> Result<(), RegistrationError> {
    let reading = Arc::clone(skills);
    registry.register::<SkillList, _>(move |_: EmptyPayload, _: HandlerContext| {
        std::future::ready(Ok((*reading.list()).clone())).boxed()
    })?;
    let following = Arc::clone(skills);
    registry.register_subscription::<SkillSubscribe, _>(
        move |_: EmptyPayload, _: HandlerContext, subscription_id: SubscriptionId| {
            let mut lists = following.watch();
            async move {
                lists.mark_changed();
                let feed =
                    watch_changes(lists, |list| std::future::ready(Ok(Some((*list).clone()))));
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    macro_rules! register {
        ($method:ty, $handler:ident) => {{
            let service = Arc::clone(skills);
            registry.register::<$method, _>(move |request, _: HandlerContext| {
                let service = Arc::clone(&service);
                async move { service.$handler(request).await }.boxed()
            })?;
        }};
    }
    register!(SkillFileRead, read_file);
    register!(SkillCreate, create);
    register!(SkillUpdate, update);
    register!(SkillCallFormRead, preview);
    register!(SkillAvailabilityUpdate, set_availability);
    register!(SkillScan, scan);
    register!(SkillRecordReattach, reattach);
    register!(SkillRecordDiscard, discard);
    Ok(())
}
