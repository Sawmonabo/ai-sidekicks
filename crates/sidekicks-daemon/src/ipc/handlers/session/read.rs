//! `session.read`: one session's record with its unsent draft, its staged files and its inbox
//! addresses laid in, its transcript cursors, its runs not yet ended and its standing events. The
//! record, cursors, runs and standing events come from the session's row, run rows and log in one
//! snapshot; the draft from the store `session.draft.update` writes.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::session::methods::{
    SessionExists, SessionExistsResponse, SessionRead, SessionReadRequest, SessionReadResponse,
    SessionRecord, SessionTargetRequest,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::addresses::SessionInboxAddresses;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::draft_store::SessionDraftStore;
use sidekicks_session::service::{SessionLogRead, SessionReadRecord, SessionService};
use sidekicks_session::staged_attachments::StagedAttachments;

// What `session.read` composes its answer from.
struct SessionReadSources {
    sessions: Arc<SessionService>,
    list: Arc<SessionListFeed>,
    drafts: Arc<SessionDraftStore>,
    attachments: Arc<dyn StagedAttachments>,
    addresses: Arc<SessionInboxAddresses>,
}

/// Registers `session.exists` and `session.read`. The latter refuses an absent session
/// with `session.notFound`.
/// Fails the start when the method is already registered.
pub(crate) fn register_session_read(
    registry: &mut MethodRegistryBuilder,
    sessions: Arc<SessionService>,
    list: Arc<SessionListFeed>,
    drafts: Arc<SessionDraftStore>,
    attachments: Arc<dyn StagedAttachments>,
    addresses: Arc<SessionInboxAddresses>,
) -> Result<(), RegistrationError> {
    let directory = Arc::clone(&sessions);
    registry.register::<SessionExists, _>(
        move |request: SessionTargetRequest, _context: HandlerContext| {
            let directory = Arc::clone(&directory);
            async move {
                let exists = directory.holds_session(request.session_id).await?;
                Ok(SessionExistsResponse { exists })
            }
            .boxed()
        },
    )?;
    let sources = Arc::new(SessionReadSources {
        sessions,
        list,
        drafts,
        attachments,
        addresses,
    });
    registry.register::<SessionRead, _>(
        move |request: SessionReadRequest, _context: HandlerContext| {
            let sources = Arc::clone(&sources);
            async move { read_session(&sources, request).await }.boxed()
        },
    )
}

async fn read_session(
    sources: &SessionReadSources,
    request: SessionReadRequest,
) -> Result<SessionReadResponse, HandlerError> {
    let session_id = request.session_id;
    let SessionLogRead {
        session,
        transcript_cursors,
        live_runs,
        standing_events,
    } = sources.sessions.read_session(request).await?;
    sources.list.retry_conversation(session_id);
    let mut held_draft = sources.drafts.read(session_id, None).await?;
    let named = held_draft
        .draft
        .extras
        .attachments
        .as_ref()
        .map_or(&[][..], |files| files.0.as_slice());
    let files = sources.attachments.read(&session_id, named).await?;
    held_draft.returned_attachments = files.returned;
    let attachments = files.staged;
    let SessionReadRecord {
        workflow_definition_id,
        id,
        state,
        shape,
        place,
        name,
        muted,
        pending_working_folder,
        created_at,
        updated_at,
        max_steps_per_turn,
        call_voice,
        permission_level,
        session_mode,
        waiting_changes,
        added_folders,
        tags,
    } = session;
    let addresses = sources.addresses.addresses_of(&session_id);
    Ok(SessionReadResponse {
        session: SessionRecord {
            workflow_definition_id,
            id,
            state,
            shape,
            place,
            name,
            muted,
            pending_working_folder,
            created_at,
            updated_at,
            held_draft,
            attachments,
            max_steps_per_turn,
            call_voice,
            permission_level,
            session_mode,
            waiting_changes,
            added_folders,
            addresses,
            tags,
        },
        transcript_cursors,
        live_runs,
        standing_events,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::FutureExt as _;
    use futures::future::BoxFuture;
    use serde_json::{Value, json};
    use sidekicks_contracts::artifacts::id::ArtifactId;
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::method::Method as _;
    use sidekicks_contracts::place::{Place, WindowsPlace};
    use sidekicks_contracts::session::draft::SessionDraftUpdate;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::session::methods::SessionRead;
    use sidekicks_ipc::call_fixtures::{context, request};
    use sidekicks_ipc::registry::{
        Dispatch as _, DispatchError, MethodRegistry, MethodRegistryBuilder, Reply,
    };
    use sidekicks_platforms::PathRules;
    use sidekicks_provider::background_work::BackgroundWorkForms;
    use sidekicks_provider::driver::DriverServices;
    use sidekicks_provider::driver::registry::ProviderRegistry;
    use sidekicks_provider::driver::test_registry::test_driver_services;
    use sidekicks_provider::port::session_inbox_address::SessionInboxAddresser;
    use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
    use sidekicks_session::addresses::SessionInboxAddresses;
    use sidekicks_session::directory::list_feed::SessionListFeed;
    use sidekicks_session::draft_store::{
        SESSION_DRAFT_STORE_STATEMENT_CAPACITY, SessionDraftStore,
    };
    use sidekicks_session::service::{SESSION_SERVICE_STATEMENT_CAPACITY, SessionService};
    use sidekicks_session::staged_attachments::{
        DraftAttachments, StagedAttachments, StagedAttachmentsError,
    };
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
    use sidekicks_store::events::log_service::test_fixture::open_log;

    use super::register_session_read;
    use crate::daemon::schema::schema_parts;
    use crate::ipc::handlers::session::draft::register_session_draft;
    use crate::provider_table::{PROVIDER_REGISTRATIONS, PROVIDERS};

    /// A session with no files staged.
    struct NoStagedAttachments;

    #[tokio::test]
    async fn a_read_carries_the_place_and_the_draft_last_saved_and_an_empty_one_once_cleared() {
        let database = TestDatabase::new(schema_parts());
        let (registry, session_id) =
            registry_over_one_session(&database, Some(session_inbox_addresser())).await;
        let read_params = json!({ "sessionId": session_id });

        // A saved file reads back from its stored extras, and a cleared draft reads empty.
        let saved = json!({
            "text": "Half a thought about the",
            "extras": { "attachments": ["01900000-0000-7000-8000-000000000001"] },
        });
        for (expected_revision, draft) in [(0, saved), (1, json!({ "text": "", "extras": {} }))] {
            save(&registry, session_id, &draft, expected_revision)
                .await
                .expect("the save is taken");
            let read = call(&registry, SessionRead::DESCRIPTOR.method, &read_params).await;
            assert_eq!(read["session"]["heldDraft"]["draft"], draft);
            assert_eq!(
                read["session"]["heldDraft"]["revision"],
                expected_revision + 1
            );
            assert_eq!(read["session"]["place"], json!({ "distro": "Ubuntu" }));
            // Neither the session's distribution nor the native system has a listener.
            assert_eq!(read["session"]["addresses"], json!([]));
        }
    }

    /// A save typed over a revision the draft has moved past, as when another device saved first,
    /// is refused and leaves the draft as it was. Mutation: drop the revision check from the save.
    #[tokio::test]
    async fn a_save_over_a_newer_draft_is_refused_and_changes_nothing() {
        let database = TestDatabase::new(schema_parts());
        let (registry, session_id) = registry_over_one_session(&database, None).await;
        let newer = json!({ "text": "Saved on the other device", "extras": {} });
        for (expected_revision, draft) in [
            (0, json!({ "text": "First", "extras": {} })),
            (1, newer.clone()),
        ] {
            save(&registry, session_id, &draft, expected_revision)
                .await
                .expect("the save is taken");
        }

        let stale = json!({ "text": "Typed over the first", "extras": {} });
        let Err(DispatchError::Refused(refusal)) = save(&registry, session_id, &stale, 1).await
        else {
            panic!("a save over a newer draft is refused");
        };

        assert_eq!(refusal.code, RefusalCode::SessionDraftRevisionStale);
        let read = call(
            &registry,
            SessionRead::DESCRIPTOR.method,
            &json!({ "sessionId": session_id }),
        )
        .await;
        assert_eq!(read["session"]["heldDraft"]["draft"], newer);
        assert_eq!(read["session"]["heldDraft"]["revision"], 2);
        assert_eq!(read["session"]["addresses"], json!([]));
    }

    impl StagedAttachments for NoStagedAttachments {
        fn read(
            &self,
            _session_id: &SessionId,
            _named: &[ArtifactId],
        ) -> BoxFuture<'_, Result<DraftAttachments, StagedAttachmentsError>> {
            async { Ok(DraftAttachments::default()) }.boxed()
        }
    }

    /// The answer of one call that succeeds.
    async fn call(registry: &MethodRegistry, method: &str, params: &Value) -> Value {
        let reply = registry
            .dispatch(request(method, Some(params)), context(1))
            .await;
        let Ok(Reply::Result(result)) = reply else {
            panic!("{method} answers a result");
        };
        serde_json::from_slice(&result.json).expect("a result is JSON")
    }

    /// `session.draft.update` and `session.read` over one session in `database` that runs in a
    /// distribution the start did not list.
    async fn registry_over_one_session(
        database: &TestDatabase,
        addresser: Option<Arc<dyn SessionInboxAddresser>>,
    ) -> (MethodRegistry, SessionId) {
        let log = open_log(database, None).await;
        let session_id = test_session_id();
        insert_session_row(
            &database.reader(),
            session_id.text().as_str(),
            None,
            Some("{\"distro\":\"Ubuntu\"}"),
        );
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            SESSION_SERVICE_STATEMENT_CAPACITY + SESSION_DRAFT_STORE_STATEMENT_CAPACITY,
        ));
        let drafts = Arc::new(SessionDraftStore::new(
            Arc::clone(&reads),
            log.writer,
            &log.followers,
        ));
        let mut builder = MethodRegistryBuilder::new();
        register_session_draft(&mut builder, Arc::clone(&drafts))
            .expect("the draft methods register");
        register_session_read(
            &mut builder,
            Arc::new(SessionService::new(
                reads,
                Arc::new(|_session_id: &SessionId| None),
            )),
            SessionListFeed::for_test(database, &log.followers),
            drafts,
            Arc::new(NoStagedAttachments),
            Arc::new(
                SessionInboxAddresses::new(
                    PathRules::Windows,
                    vec![Some(Place::Windows(WindowsPlace::Value))],
                    true,
                    addresser,
                )
                .expect("the places fit the computer"),
            ),
        )
        .expect("session.read registers");
        (builder.freeze(), session_id)
    }

    /// A registered inbox driver whose daemon services have yet to bind any listeners.
    fn session_inbox_addresser() -> Arc<dyn SessionInboxAddresser> {
        let services = DriverServices {
            reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(PROVIDERS)),
            background_work: Arc::new(BackgroundWorkForms::of_providers(PROVIDERS)),
            ..test_driver_services()
        };
        ProviderRegistry::register_from(PROVIDER_REGISTRATIONS, &services)
            .drivers()
            .find_map(|(_, driver)| driver.session_inbox_addresser())
            .expect("a provider in the table answers a session inbox")
    }

    /// Saves `draft` over `expected_revision` and answers the reply.
    async fn save(
        registry: &MethodRegistry,
        session_id: SessionId,
        draft: &Value,
        expected_revision: u64,
    ) -> Result<Reply, DispatchError> {
        let params = json!({
            "sessionId": session_id,
            "draft": draft,
            "expectedRevision": expected_revision,
        });
        registry
            .dispatch(
                request(SessionDraftUpdate::DESCRIPTOR.method, Some(&params)),
                context(1),
            )
            .await
    }
}
