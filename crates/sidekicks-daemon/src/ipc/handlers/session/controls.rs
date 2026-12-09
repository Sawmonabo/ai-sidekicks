//! The session controls a client calls on the session's provider: `session.permissionLevel.update`
//! and `session.mode.update` move the level and the Build or Plan mode, `session.sideQuestion.ask`
//! asks on a throwaway copy of the conversation, `session.context.compact` compacts the
//! conversation, whether a run is live or the session is at rest, `session.codeReview.start`
//! queues the provider's own review, and `session.providerCommand.subscribe` follows the live `/`
//! list. Each refuses a session the daemon does not hold, then one whose provider no driver
//! answers, before anything changes or opens.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandEntry, ProviderCommandListResponse,
};
use sidekicks_contracts::provider::driver::compaction::{
    CompactionRefusal, SessionContextCompactResponse,
};
use sidekicks_contracts::session::controls::methods::{
    SessionAddressedRequest, SessionCodeReviewStart, SessionCodeReviewStartRequest,
    SessionContextCompact, SessionContextCompactRequest, SessionModeUpdate,
    SessionModeUpdateRequest, SessionModeUpdateResponse, SessionPermissionLevelUpdate,
    SessionPermissionLevelUpdateRequest, SessionPermissionLevelUpdateResponse,
    SessionProviderCommandList, SessionProviderCommandSubscribe, SessionServerPrompt,
    SessionSideQuestionAsk, SessionSideQuestionAskRequest, SessionSideQuestionAskResponse,
    SideQuestionId,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::params_and_results::CompactContextParams;
use sidekicks_provider::driver::session_control::{
    AskSideQuestionParams, SideQuestionPurpose, SubscribeProviderCommandsParams,
};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::controls::SideQuestionSource;
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::idle_sleep::{IdleSleepError, SessionIdleSleep};
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::run::stored_leg::read_session_leg;

use crate::ipc::handlers::driver::DriverMethodSources;

/// What the session controls read and act through.
pub(crate) struct SessionControlMethods {
    /// The reads that resolve a session's driver, and the drivers.
    pub(crate) sources: Arc<DriverMethodSources>,
    /// Moves a session's level and mode by where the session's process stands, and composes a side
    /// question's resume material.
    pub(crate) provider_sessions: Arc<ProviderSessions>,
    /// Queues a review as a session's next item.
    pub(crate) run_queue: Arc<RunQueue>,
    /// The bindings' cursors, which mark a side question's copy in flight on its binding.
    pub(crate) binding_cursors: Arc<RunBindingCursors>,
    /// The idle sleep, which holds a session's process up through a compaction, waking it first.
    pub(crate) idle_sleep: Arc<SessionIdleSleep>,
}

/// Registers the six session controls over `methods`, each refusing by the codes its method lists,
/// a refused move keeping nothing and a refused follow leaving nothing open. Fails the start when
/// one is already registered.
pub(crate) fn register_session_controls(
    registry: &mut MethodRegistryBuilder,
    methods: SessionControlMethods,
) -> Result<(), RegistrationError> {
    let methods = Arc::new(methods);
    let leveling = Arc::clone(&methods);
    registry.register::<SessionPermissionLevelUpdate, _>(
        move |request: SessionPermissionLevelUpdateRequest, _context: HandlerContext| {
            let methods = Arc::clone(&leveling);
            async move {
                let SessionPermissionLevelUpdateRequest { session_id, level } = request;
                methods.sources.resolve_driver(session_id).await?;
                methods
                    .provider_sessions
                    .change_level(session_id, level)
                    .await?;
                Ok(SessionPermissionLevelUpdateResponse { session_id, level })
            }
            .boxed()
        },
    )?;
    let moding = Arc::clone(&methods);
    registry.register::<SessionModeUpdate, _>(
        move |request: SessionModeUpdateRequest, _context: HandlerContext| {
            let methods = Arc::clone(&moding);
            async move {
                let SessionModeUpdateRequest { session_id, mode } = request;
                methods.sources.resolve_driver(session_id).await?;
                methods
                    .provider_sessions
                    .change_mode(session_id, mode)
                    .await?;
                Ok(SessionModeUpdateResponse { session_id, mode })
            }
            .boxed()
        },
    )?;
    let asking = Arc::clone(&methods);
    registry.register::<SessionSideQuestionAsk, _>(
        move |request: SessionSideQuestionAskRequest, _context: HandlerContext| {
            let methods = Arc::clone(&asking);
            async move { ask_side_question(&methods, request).await }.boxed()
        },
    )?;
    let compacting = Arc::clone(&methods);
    registry.register::<SessionContextCompact, _>(
        move |request: SessionContextCompactRequest, _context: HandlerContext| {
            let methods = Arc::clone(&compacting);
            async move { compact_context(&methods, request.session_id).await }.boxed()
        },
    )?;
    let reviewing = Arc::clone(&methods);
    registry.register::<SessionCodeReviewStart, _>(
        move |request: SessionCodeReviewStartRequest, _context: HandlerContext| {
            let methods = Arc::clone(&reviewing);
            async move { Ok(methods.run_queue.queue_review(request).await?) }.boxed()
        },
    )?;
    registry.register_subscription::<SessionProviderCommandSubscribe, _>(
        move |request: SessionAddressedRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let methods = Arc::clone(&methods);
            async move {
                let feed = follow_provider_commands(&methods.sources, request.session_id).await?;
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

// Asks on a copy forked from the session's newest conversation, which the driver takes from its
// live process where one runs; the answer lands as an event under the minted id, before the call
// answers or after it, as the provider answers.
async fn ask_side_question(
    methods: &SessionControlMethods,
    request: SessionSideQuestionAskRequest,
) -> Result<SessionSideQuestionAskResponse, HandlerError> {
    let SessionSideQuestionAskRequest {
        session_id,
        question,
    } = request;
    let (_, driver) = methods.sources.resolve_driver(session_id).await?;
    // A session that never ran has no conversation to ask about, and no binding to record on.
    let Some(SideQuestionSource { binding_id, resume }) = methods
        .provider_sessions
        .side_question_source(session_id)
        .await?
    else {
        return Err(DomainError::new(
            "The session has no conversation to ask about yet",
            RefusalCode::SessionSideQuestionRefused,
        )
        .into());
    };
    let side_question_id =
        SideQuestionId::try_from(mint_uuid_v7()).expect("a minted UUID is a side question id");
    // The driver answers once the copy has ended, so the copy rides its binding until then.
    let _copy = methods
        .binding_cursors
        .hold_copy(session_id, binding_id.clone());
    // The answer's text is dropped: the session's stream already drew it.
    let _drawn = driver
        .ask_side_question(AskSideQuestionParams {
            session_id,
            purpose: SideQuestionPurpose::Person,
            binding_id,
            side_question_id,
            question: question.0.into_string(),
            resume: Some(resume),
        })
        .await?;
    Ok(SessionSideQuestionAskResponse {
        session_id,
        side_question_id,
    })
}

// Refused in order: the session, then a provider no driver answers, then a driver without the
// flag. A session that never ran is answered `noConversation` next, before any process starts:
// no provider conversation exists, and a provider may compact an empty one and report success.
// Only then is the session's process held up, woken first where it sleeps, so the idle sleep never
// stops it under the compaction; the driver's answer is data.
async fn compact_context(
    methods: &SessionControlMethods,
    session_id: SessionId,
) -> Result<SessionContextCompactResponse, HandlerError> {
    let (provider, driver) = methods.sources.resolve_driver(session_id).await?;
    methods
        .sources
        .providers
        .check_capability(&provider, DriverCapabilityFlag::ContextCompaction)?;
    let leg = read_session_leg(&methods.sources.pool, session_id)
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    if leg.is_none() {
        return Ok(SessionContextCompactResponse::Refused {
            reason: CompactionRefusal::NoConversation,
        });
    }
    let _awake = methods
        .idle_sleep
        .hold(session_id)
        .await
        .map_err(|failure| hold_failure(session_id, &failure))?;
    Ok(driver
        .compact_context(CompactContextParams { session_id })
        .await?)
}

// What a failed hold of the session's process answers: the idle sleep's refusal as itself, a
// driver's failure as the driver's own, a process its resume did not bring up as that resume's
// failure answers everywhere, one the provider left asleep or the daemon's stop left down as a
// bare `provider.unavailable`, and a failed read or write of the idle sleep's own as a fault in
// the daemon. A fault, and a refusal whose own answer keeps a failure, keep the shared one.
fn hold_failure(session_id: SessionId, failure: &Arc<IdleSleepError>) -> HandlerError {
    let underneath = || -> Box<dyn Error + Send + Sync> { Box::new(Arc::clone(failure)) };
    match &**failure {
        IdleSleepError::Refused(refusal) => {
            HandlerError::Refused(refusal.copy_with_source(underneath))
        }
        IdleSleepError::Driver(driver) => driver.copy_with_source(underneath).into(),
        IdleSleepError::ProcessNotWoken { cause, .. } => {
            match cause.downcast_ref::<ProviderSessionError>() {
                Some(not_woken) => not_woken.answer(underneath),
                None => HandlerError::Internal(underneath()),
            }
        }
        IdleSleepError::NotWoken { .. } | IdleSleepError::WakeAbandoned { .. } => {
            HandlerError::Refused(
                DomainError::new(
                    "The provider's process could not be woken",
                    RefusalCode::ProviderUnavailable,
                )
                .with_detail(json!({ "sessionId": session_id })),
            )
        }
        IdleSleepError::Database(_)
        | IdleSleepError::Pool(_)
        | IdleSleepError::Write(_)
        | IdleSleepError::Schedule(_) => HandlerError::Internal(underneath()),
    }
}

// Follows the session's live `/` list, gated on the provider's command list before the driver
// follows anything, so a refusal leaves nothing open.
async fn follow_provider_commands(
    sources: &DriverMethodSources,
    session_id: SessionId,
) -> Result<Box<dyn Feed<Emission = SessionProviderCommandList>>, HandlerError> {
    let (provider, driver) = sources.resolve_driver(session_id).await?;
    sources
        .providers
        .check_capability(&provider, DriverCapabilityFlag::ProviderCommands)?;
    let feed = LatestValueFeed::open(|outlet| async move {
        let subscription = driver.subscribe_provider_commands(
            SubscribeProviderCommandsParams { session_id },
            Arc::new(move |list: ProviderCommandListResponse| {
                outlet.send(session_command_list(session_id, list));
            }),
        );
        Ok(move || drop(subscription))
    })
    .await?;
    Ok(Box::new(feed))
}

// The wire's `/` list: the provider's commands and skills, and each working server's prompts under
// that server's name with the title it gives.
fn session_command_list(
    session_id: SessionId,
    list: ProviderCommandListResponse,
) -> SessionProviderCommandList {
    let mut commands = Vec::new();
    let mut server_prompts = Vec::new();
    for group in list.bindings.into_vec() {
        for entry in group.entries {
            match entry {
                ProviderCommandEntry::Prompt {
                    name,
                    description,
                    server,
                    title,
                    ..
                } => server_prompts.push(SessionServerPrompt {
                    server_name: server,
                    name: name.into(),
                    title,
                    description: description.map(ComposedText::from),
                }),
                command @ (ProviderCommandEntry::Command { .. }
                | ProviderCommandEntry::Skill { .. }) => commands.push(command),
            }
        }
    }
    SessionProviderCommandList {
        session_id,
        commands,
        server_prompts,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_ipc::registry::HandlerError;
    use sidekicks_provider::account::registry::open_test_registry;
    use sidekicks_provider::driver::capabilities::{DriverCapabilities, DriverCapabilityFlags};
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::stand_in_providers::stand_in_descriptor_of;
    use sidekicks_provider::driver::test_registry::{first_provider, registry_of_first_provider};
    use sidekicks_std::port_registration::PortRegistration;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, insert_lead, test_session_id,
    };

    use super::follow_provider_commands;
    use crate::daemon::schema::schema_parts;
    use crate::ipc::handlers::driver::{DRIVER_METHODS_STATEMENT_CAPACITY, DriverMethodSources};

    // A `/` list follow on a provider that does not offer its command list is refused before the
    // driver is asked to follow anything. Killed by the capability gate moved after the subscribe.
    #[tokio::test]
    async fn a_command_list_follow_is_refused_before_the_driver_follows() {
        let database = TestDatabase::new(schema_parts());
        let schema = database.opener()().expect("the test creates its database");
        let session_id = test_session_id();
        insert_session_row(&schema, session_id.text().as_str(), None, None);
        insert_lead(&database, session_id, first_provider().as_str());
        let mut driver = MockProviderDriver::new();
        driver.expect_subscribe_provider_commands().never();
        let providers = registry_of_first_provider(Arc::new(driver));
        providers
            .record_capabilities(
                &first_provider(),
                DriverCapabilities {
                    flags: DriverCapabilityFlags::from_fn(|_| false),
                    contract_version: FreeFormText::new("1".to_owned()).expect("valid text"),
                },
            )
            .expect("the first provider is registered");
        let sources = DriverMethodSources {
            pool: Arc::new(DatabaseReadPool::new(
                database.path(),
                DRIVER_METHODS_STATEMENT_CAPACITY,
            )),
            providers: Arc::new(providers),
            read_damaged_from_sequence: Arc::new(|_: &SessionId| None),
            price_list: Arc::new(PortRegistration::new("price list")),
            // No account is read, so the homes' folder is never made.
            accounts: Arc::new(
                open_test_registry(
                    &database,
                    &database.path().with_file_name("data"),
                    Arc::new(stand_in_descriptor_of),
                )
                .await
                .0,
            ),
        };

        let followed = follow_provider_commands(&sources, session_id).await;

        let Err(HandlerError::Refused(refusal)) = followed else {
            panic!("the follow is refused");
        };
        assert_eq!(refusal.code, RefusalCode::ProviderCapabilityUnsupported);
    }
}
