//! The session controls a client calls on the session's provider: `session.permissionLevel.update`
//! and `session.mode.update` move the level and the Build or Plan mode, `session.sideQuestion.ask`
//! asks on a throwaway copy of the conversation, `session.context.compact` compacts the
//! conversation, at once or held on the lead's queue until no turn runs, `session.codeReview.start`
//! queues the provider's own review, and `session.providerCommand.subscribe` follows the `/` list,
//! idle or busy. Each refuses a session the daemon does not hold, then one whose provider no driver
//! answers, before anything changes or opens.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::machine::settings::MachineSettingsChange;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandEntry, ProviderCommandListResponse,
};
use sidekicks_contracts::session::controls::events::usage::LowerCreditChoice;
use sidekicks_contracts::session::controls::methods::{
    SessionAcknowledgment, SessionAddressedRequest, SessionAutoCompactUpdate,
    SessionAutoCompactUpdateRequest, SessionCodeReviewStart, SessionCodeReviewStartRequest,
    SessionCommandAnswer, SessionContextCompact, SessionContextCompactRequest, SessionModeUpdate,
    SessionModeUpdateRequest, SessionModeUpdateResponse, SessionPermissionLevelUpdate,
    SessionPermissionLevelUpdateRequest, SessionPermissionLevelUpdateResponse,
    SessionProviderCommandAnswer, SessionProviderCommandList, SessionProviderCommandRequest,
    SessionProviderCommandSubscribe, SessionServerPrompt, SessionSideQuestionAsk,
    SessionSideQuestionAskRequest, SessionSideQuestionAskResponse, SessionUsageAnswer,
    SessionUsageAnswerRequest, SessionUsageRespond, SideQuestionId,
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
use sidekicks_provider::driver::session_control::{
    AnswerSessionCommandParams, AskSideQuestionParams, SideQuestionPurpose,
    SubscribeProviderCommandsParams,
};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_queue::provider_session::resume::StoredResume;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::driver_resolution::read_session_driver;
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_session::run::binding_cursors::RunBindingCursors;

use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::ipc::handlers::driver::{DriverMethodReadError, DriverMethodSources};

/// What the session controls read and act through.
pub(crate) struct SessionControlMethods {
    /// The reads that resolve a session's driver, and the drivers.
    pub(crate) sources: Arc<DriverMethodSources>,
    /// Moves a session's level and mode by where the session's process stands, and composes a side
    /// question's resume material.
    pub(crate) provider_sessions: Arc<ProviderSessions>,
    /// Queues a review as a session's next item, and compacts a session's conversation or holds
    /// the compaction behind its running turn.
    pub(crate) run_queue: Arc<RunQueue>,
    /// The bindings' cursors, which mark a side question's copy in flight on its binding.
    pub(crate) binding_cursors: Arc<RunBindingCursors>,
}

/// Registers the session controls over `methods`, each refusing by the codes its method lists,
/// a refused move keeping nothing and a refused follow leaving nothing open. Fails the start when
/// one is already registered.
pub(crate) fn register_session_controls(
    registry: &mut MethodRegistryBuilder,
    methods: SessionControlMethods,
    readings: Arc<ContextReadings>,
    file: Arc<MachineSettingsFile>,
) -> Result<(), RegistrationError> {
    let methods = Arc::new(methods);
    let leveling = Arc::clone(&methods);
    registry.register::<SessionPermissionLevelUpdate, _>(
        move |request: SessionPermissionLevelUpdateRequest, _context: HandlerContext| {
            let methods = Arc::clone(&leveling);
            async move {
                let SessionPermissionLevelUpdateRequest {
                    session_id,
                    level,
                    first_send,
                } = request;
                methods.sources.resolve_driver(session_id).await?;
                methods
                    .provider_sessions
                    .change_level(session_id, level, first_send.as_ref())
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
                let SessionModeUpdateRequest {
                    session_id,
                    mode,
                    first_send,
                } = request;
                methods.sources.resolve_driver(session_id).await?;
                methods
                    .provider_sessions
                    .change_mode(session_id, mode, first_send.as_ref())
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
    let usage_settings = Arc::clone(&file);
    let changing = Arc::clone(&methods);
    registry.register::<SessionAutoCompactUpdate, _>(
        move |request: SessionAutoCompactUpdateRequest, _context: HandlerContext| {
            let methods = Arc::clone(&changing);
            let file = Arc::clone(&file);
            let readings = Arc::clone(&readings);
            async move {
                methods.sources.providers.lookup(&request.provider)?;
                let settings = file.read().await?.settings;
                let default = settings
                    .provider_knobs
                    .knobs_of(&request.provider)
                    .auto_compact_percent;
                methods
                    .provider_sessions
                    .change_auto_compact(request, default, &readings)
                    .await
            }
            .boxed()
        },
    )?;
    let compacting = Arc::clone(&methods);
    registry.register::<SessionContextCompact, _>(
        move |request: SessionContextCompactRequest, context: HandlerContext| {
            let methods = Arc::clone(&compacting);
            async move {
                Ok(methods
                    .run_queue
                    .compact_context(request, context.cancellation.into())
                    .await?)
            }
            .boxed()
        },
    )?;
    let reviewing = Arc::clone(&methods);
    registry.register::<SessionCodeReviewStart, _>(
        move |request: SessionCodeReviewStartRequest, _context: HandlerContext| {
            let methods = Arc::clone(&reviewing);
            async move { Ok(methods.run_queue.queue_review(request).await?) }.boxed()
        },
    )?;
    let usage = Arc::clone(&methods);
    registry.register::<SessionUsageRespond, _>(
        move |request: SessionUsageAnswerRequest, _context: HandlerContext| {
            let methods = Arc::clone(&usage);
            let settings = Arc::clone(&usage_settings);
            async move {
                let dismiss = matches!(
                    &request.answer,
                    SessionUsageAnswer::LowerCredit {
                        choice: LowerCreditChoice::Never,
                        ..
                    }
                );
                let session_id = request.session_id;
                let refused = || {
                    DomainError::new(
                        "This usage notice is no longer available.",
                        RefusalCode::SessionChangeRefused,
                    )
                };
                let (_, driver) = methods.sources.resolve_driver(session_id).await?;
                methods
                    .provider_sessions
                    .resume_after_restart(session_id)
                    .await?;
                if !driver
                    .answer_usage_notice(request)
                    .ok_or_else(refused)?
                    .await?
                {
                    return Err(refused().into());
                }
                if dismiss {
                    settings
                        .update(MachineSettingsChange::LowerCreditModelDismissed(true))
                        .await?;
                }
                Ok(SessionAcknowledgment { session_id })
            }
            .boxed()
        },
    )?;
    let answering = Arc::clone(&methods);
    registry.register::<SessionProviderCommandAnswer, _>(
        move |request: SessionProviderCommandRequest, _context: HandlerContext| {
            let methods = Arc::clone(&answering);
            async move {
                let session_id = request.session_id;
                if let Err(error) = methods
                    .provider_sessions
                    .resume_after_restart(session_id)
                    .await
                {
                    if let ProviderSessionError::NoConversation { .. } = error {
                        // A missing conversation cannot turn a session setting into a prompt.
                        let (provider, _) = methods.sources.resolve_driver(session_id).await?;
                        let word = request.text.as_str().strip_prefix('/').and_then(|text| {
                            text.split(sidekicks_contracts::wire::text::is_ecmascript_whitespace)
                                .next()
                        });
                        let routes = methods
                            .sources
                            .providers
                            .descriptor(&provider)?
                            .command_routes;
                        if !routes.iter().any(|&(name, _)| Some(name) == word) {
                            return Ok(SessionCommandAnswer::NotAnswered {});
                        }
                    }
                    return Err(error.into());
                }
                let (_, driver) = methods.sources.resolve_driver(session_id).await?;
                Ok(driver
                    .answer_session_command(AnswerSessionCommandParams {
                        session_id,
                        text: request.text.into_string(),
                    })
                    .await?)
            }
            .boxed()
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
    let Some(StoredResume {
        driver,
        binding_id,
        resume,
    }) = methods
        .provider_sessions
        .read_stored_resume(session_id)
        .await?
    else {
        // Distinguish a missing session or provider from one that has yet to run.
        methods.sources.resolve_driver(session_id).await?;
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

// Follows the session's `/` list, gated on the provider's command list before the driver follows
// anything, so a refusal leaves nothing open. The driver gets the account the session is bound
// to, which a session with no live process has its list read on.
async fn follow_provider_commands(
    sources: &DriverMethodSources,
    session_id: SessionId,
) -> Result<Box<dyn Feed<Emission = SessionProviderCommandList>>, HandlerError> {
    let (provider, provider_account_id, driver) = read_session_driver::<DriverMethodReadError>(
        &sources.pool,
        &sources.providers,
        sources.read_damaged_from_sequence.as_ref(),
        session_id,
    )
    .await?;
    sources
        .providers
        .check_capability(&provider, DriverCapabilityFlag::ProviderCommands)?;
    let skills_use_slash = sources.providers.descriptor(&provider)?.skill_call_sigil == "/";
    let feed = LatestValueFeed::open(|outlet| async move {
        let subscription = driver.subscribe_provider_commands(
            SubscribeProviderCommandsParams {
                session_id,
                provider_account_id,
            },
            Arc::new(move |list: ProviderCommandListResponse| {
                outlet.send(session_command_list(session_id, skills_use_slash, list));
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
    skills_use_slash: bool,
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
                    invocation,
                    arguments,
                    ..
                } => server_prompts.push(SessionServerPrompt {
                    invocation,
                    arguments,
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
        skills_use_slash,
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
    use sidekicks_provider::driver::capabilities::{DriverCapabilities, DriverCapabilityFlags};
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::test_registry::{first_provider, registry_of_first_provider};
    use sidekicks_std::port_registration::PortRegistration;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, insert_lead, test_session_id,
    };
    use sidekicks_store::events::session::read::DamagedFromSequenceReader;

    use super::follow_provider_commands;
    use crate::daemon::schema::schema_parts;
    use crate::ipc::handlers::driver::DriverMethodSources;
    use crate::orchestration::session_directory::SessionDirectory;

    /// The statements each read connection of the tests keeps prepared.
    const READ_STATEMENT_CAPACITY: usize = 2;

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
        let pool = Arc::new(DatabaseReadPool::new(
            database.path(),
            READ_STATEMENT_CAPACITY,
        ));
        let providers = Arc::new(providers);
        let read_damaged_from_sequence: Arc<DamagedFromSequenceReader> =
            Arc::new(|_: &SessionId| None);
        let sources = DriverMethodSources {
            directory: Arc::new(SessionDirectory {
                pool: Arc::clone(&pool),
                providers: Arc::clone(&providers),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
            }),
            pool,
            providers,
            read_damaged_from_sequence,
            price_list: Arc::new(PortRegistration::new("price list")),
        };

        let followed = follow_provider_commands(&sources, session_id).await;

        let Err(HandlerError::Refused(refusal)) = followed else {
            panic!("the follow is refused");
        };
        assert_eq!(refusal.code, RefusalCode::ProviderCapabilityUnsupported);
    }
}
