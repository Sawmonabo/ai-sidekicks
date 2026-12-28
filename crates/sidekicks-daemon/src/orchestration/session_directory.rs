//! The session directory: every session a session tool can name, the ones this daemon hosts on any
//! provider and the ones a person typed in a terminal, whether a provider's shared service holds
//! them or they run on their own, and the one resolution of a name or id a model passes to the
//! session it names.
//!
//! The list follows writer changes separately. Each lookup reads the sessions' rows, every
//! driver's terminal sessions and this computer's name as they are then, so a session started or
//! renamed, a terminal that left or a computer renamed since the daemon started is seen, and a
//! restart has nothing to rebuild.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all, try_join_all};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::{
    TerminalProviderSession, TerminalProviderSessionState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    SharedTerminalSession, StandaloneTerminalActivity, StandaloneTerminalSession,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::session_directory_lookup::{DirectoryMatch, SessionDirectoryLookup};
use sidekicks_session::directory::lookups::DISPLAY_TITLE;
use sidekicks_session::run::stored_leg::{LeadBinding, read_lead_binding_on};
use sidekicks_std::error_description::describe_error;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::session::ownership::local_owner_sql;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use sidekicks_store::machine::local::{LocalMachineError, read_local_machine};
use sidekicks_workspace::project::records::session_project_sql;
use sidekicks_workspace::project::service::project_name_of;
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};
use sidekicks_workspace::wsl::distribution_place;

mod identity;
mod ownership;
pub(crate) mod reported;
mod title;
pub(crate) use identity::resolve_session_reference;
use identity::{Conversation, ConversationHome, OwnershipIssue, join_conversations};

/// The word `session_update` and `session_group` read as the calling session.
pub(crate) const THIS_SESSION: &str = "this";

/// Where the shared-name refusal places a session that belongs to no project: a chat, or a session
/// typed in a terminal whose provider names no folder.
const NO_PROJECT: &str = "no project";

// Every session this daemon hosts that is not being purged, in the table's order, with its
// project's name.
static HOSTED_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT hosted.id, hosted.name, hosted.state,
                (SELECT owning.name FROM projects AS owning WHERE owning.id = {}), {}
           FROM sessions AS hosted
          WHERE hosted.state <> '{}' AND {}
          ORDER BY hosted.rowid",
        session_project_sql("hosted.id"),
        *DISPLAY_TITLE,
        <&'static str>::from(SessionState::PurgeRequested),
        local_owner_sql("hosted.id"),
    )
});

/// The daemon's session directory, built once at its start over the daemon's reads and drivers.
pub(crate) struct SessionDirectory {
    /// The daemon's read connections, which read the sessions' rows, their leads and this machine.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The drivers, each asked for the sessions a person typed in a terminal, those its shared
    /// service holds and those that run on their own.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Where each session's log reads as damaged, so a lead is read from its readable part only.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
}

/// How a session came to be in the directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionOrigin {
    /// This daemon hosts it.
    Hosted,
    /// A person typed it in a terminal and the provider's shared service the daemon runs holds it,
    /// standing as the service says.
    SharedService(TerminalProviderSessionState),
    /// A person typed it in a terminal and it runs on its own, doing what its provider's record
    /// says.
    OnItsOwn(StandaloneTerminalActivity),
}

/// One session a session tool can name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionDirectoryEntry {
    /// The app session's id where one exists, otherwise a private conversation reference.
    pub(crate) id: String,
    /// Whether the app holds a session record, even while a terminal owns the live route.
    pub(crate) has_record: bool,
    conversation: Option<Conversation>,
    ownership_issue: Option<OwnershipIssue>,
    /// Its routing name, including any terminal alias. Only an id reaches an unnamed entry.
    pub(crate) name: Option<String>,
    /// An unnamed session's display title. Never an address.
    pub(crate) preview: Option<String>,
    /// The provider it runs on.
    pub(crate) provider: ProviderId,
    /// The model its lead runs on now; for a session typed in a terminal, the one its provider
    /// names, else `None`.
    pub(crate) model: Option<String>,
    /// Its project's name: a hosted session's project, or for a session typed in a terminal the
    /// name a project in its folder takes; `None` for a chat and for a terminal session whose
    /// provider names no folder.
    pub(crate) project: Option<String>,
    /// The folder a session typed in a terminal runs in, where its provider names it; `None` for a
    /// hosted session.
    pub(crate) folder: Option<PathBuf>,
    /// The name of the computer it runs on.
    pub(crate) computer: Arc<str>,
    /// Whether the person archived it.
    pub(crate) is_archived: bool,
    /// How it came to be in the directory.
    pub(crate) origin: SessionOrigin,
}

/// Every session the directory could read, and each provider whose sessions typed in a terminal
/// could not be read, so a session missing from the entries is never read as gone.
#[derive(Debug)]
pub(crate) struct SessionDirectoryListing {
    /// The sessions, in the directory's order.
    pub(crate) entries: Vec<SessionDirectoryEntry>,
    /// The providers whose terminal list failed, in the drivers' order.
    pub(crate) unread: Vec<UnreadTerminalSessions>,
}

/// A provider whose sessions typed in a terminal could not be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UnreadTerminalSessions {
    /// Why, in words naming the provider by the name its driver gives itself.
    pub(crate) cause: String,
}

/// How a tool reads a reference to the session calling it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CallerReference {
    /// The tool cannot act on the calling session and refuses it with this text, given the
    /// caller's name (`session_wait`, `session_stop`, `session_ask`).
    Refused(fn(&str) -> String),
    /// `"this"` names the calling session (`session_update`, `session_group`).
    ThisNamesCaller,
    /// The calling session resolves like any other.
    AnySession,
}

/// Why the directory could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionDirectoryError {
    /// No read connection could be had.
    #[error("no connection could read the sessions")]
    Read(#[from] DatabaseReadError),
    /// The sessions' rows or a lead could not be read.
    #[error("the sessions' rows could not be read")]
    Query(#[from] rusqlite::Error),
    /// The execution place of a saved conversation could not be read.
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    /// The lead's native conversation could not be located.
    #[error("the lead's original configuration home is unavailable")]
    MissingHome,
    /// This machine's row could not be read.
    #[error(transparent)]
    LocalMachine(#[from] LocalMachineError),
    /// This machine has no row, so its sessions have no computer to name.
    #[error("this machine's row is not recorded")]
    NoLocalMachine,
}

// One driver's sessions typed in a terminal as its two lists read: those its shared service holds
// and those that run on their own.
struct DriverTerminalSessions<'registry> {
    provider: &'registry ProviderId,
    in_service: Result<Vec<SharedTerminalSession>, DriverError>,
    standalone: Result<Vec<StandaloneTerminalSession>, DriverError>,
}

struct SavedLead {
    snapshot: LeadBinding,
    scope: Option<(Conversation, ConversationHome)>,
}

// One hosted session's directory facts as its row and its lead's binding give them.
struct HostedSession {
    id: SessionId,
    ownership_issue: Option<OwnershipIssue>,
    conversation: Option<Conversation>,
    name: Option<String>,
    title: String,
    state: SessionState,
    project: Option<String>,
    provider: ProviderId,
    model: String,
}

impl SessionDirectory {
    /// Every session in the directory as it is now: the hosted ones in the table's order, then
    /// each driver's sessions typed in a terminal in the drivers' order, those its shared service
    /// holds before those that run on their own. A hosted session whose readable log names no lead
    /// is bound to no provider here and is left out. A driver's terminal list that cannot be read
    /// is named among the unread beside the entries. An incomplete list can still
    /// resolve displayed ids and the calling session, but cannot prove a name unique. Fails
    /// when a read of the daemon's own rows fails.
    pub(crate) async fn read_entries(
        &self,
    ) -> Result<SessionDirectoryListing, SessionDirectoryError> {
        let (machine, hosted, terminal) = tokio::join!(
            async {
                read_local_machine(&self.pool)
                    .await?
                    .ok_or(SessionDirectoryError::NoLocalMachine)
            },
            self.read_hosted_sessions(),
            self.read_terminal_sessions(),
        );
        let (machine, hosted) = (machine?, hosted?);
        let computer: Arc<str> = machine.name.into();
        let mut entries: Vec<SessionDirectoryEntry> = hosted
            .into_iter()
            .map(|session| SessionDirectoryEntry {
                id: session.id.to_string(),
                has_record: true,
                conversation: session.conversation,
                ownership_issue: session.ownership_issue,
                preview: session.name.is_none().then_some(session.title),
                name: session.name,
                provider: session.provider,
                model: Some(session.model),
                project: session.project,
                folder: None,
                computer: Arc::clone(&computer),
                is_archived: session.state == SessionState::Archived,
                origin: SessionOrigin::Hosted,
            })
            .collect();
        let mut unread = Vec::new();
        for DriverTerminalSessions {
            provider,
            in_service,
            standalone,
        } in terminal
        {
            if standalone.is_err() {
                for entry in &mut entries {
                    if &entry.provider == provider
                        && entry.has_record
                        && entry.reference().is_some()
                    {
                        entry.ownership_issue = Some(OwnershipIssue::Unverified);
                    }
                }
            }
            let in_service = self.listed_or_unread(provider, in_service, &mut unread);
            let standalone = self.listed_or_unread(provider, standalone, &mut unread);
            entries.extend(in_service.into_iter().map(
                |SharedTerminalSession { session, reference }| {
                    let folder = session.folder.map(|folder| PathBuf::from(folder.as_str()));
                    let shown = session.name.as_str().to_owned();
                    let (name, preview) = if session.is_named {
                        (Some(shown), None)
                    } else {
                        // The provider may put its private thread id in place of a preview.
                        (None, (shown != session.thread_id.as_str()).then_some(shown))
                    };
                    SessionDirectoryEntry {
                        id: reference.to_string(),
                        has_record: false,
                        conversation: Some(Conversation::new(
                            reference,
                            session.thread_id.as_str().to_owned(),
                        )),
                        ownership_issue: None,
                        name,
                        preview,
                        provider: session.provider,
                        model: session.model.map(|model| model.as_str().to_owned()),
                        project: folder.as_deref().map(folder_project_name),
                        folder,
                        computer: Arc::clone(&computer),
                        is_archived: false,
                        origin: SessionOrigin::SharedService(session.state),
                    }
                },
            ));
            entries.extend(
                standalone
                    .into_iter()
                    .map(|session: StandaloneTerminalSession| SessionDirectoryEntry {
                        id: session.reference.to_string(),
                        has_record: false,
                        conversation: Some(Conversation::new(session.reference, session.id)),
                        ownership_issue: session
                            .process_id
                            .is_none()
                            .then_some(OwnershipIssue::Unverified),
                        name: session.name,
                        preview: None,
                        provider: provider.clone(),
                        model: None,
                        project: session.folder.as_deref().map(folder_project_name),
                        folder: session.folder,
                        computer: Arc::clone(&computer),
                        is_archived: false,
                        origin: SessionOrigin::OnItsOwn(session.activity),
                    }),
            );
        }
        Ok(SessionDirectoryListing {
            entries: join_conversations(entries),
            unread,
        })
    }

    // The sessions `listed` holds; where `provider`'s list failed, none, the failure logged and
    // pushed on `unread` named by its driver's name.
    fn listed_or_unread<Session>(
        &self,
        provider: &ProviderId,
        listed: Result<Vec<Session>, DriverError>,
        unread: &mut Vec<UnreadTerminalSessions>,
    ) -> Vec<Session> {
        match listed {
            Ok(sessions) => sessions,
            Err(error) => {
                unread.push(self.unread_cause(provider, &error));
                Vec::new()
            }
        }
    }

    // Why `provider`'s terminal list failed with `error`, logged, named by its driver's name.
    fn unread_cause(&self, provider: &ProviderId, error: &DriverError) -> UnreadTerminalSessions {
        tracing::warn!(
            %provider,
            error = error as &(dyn std::error::Error + 'static),
            "a provider's sessions typed in a terminal could not be read for the directory"
        );
        let name = self
            .providers
            .descriptor(provider)
            .expect("each listed driver's provider is registered")
            .name;
        UnreadTerminalSessions {
            cause: format!(
                "{name}'s sessions typed in a terminal could not be read: {}",
                describe_error(error)
            ),
        }
    }

    /// The sessions typed in a terminal that a provider's shared service holds, each driver's in
    /// the drivers' order, as each driver lists them. Fails as a driver's list fails, so a service
    /// that is on never reads as holding none.
    pub(crate) async fn read_shared_service_sessions(
        &self,
    ) -> Result<Vec<TerminalProviderSession>, DriverError> {
        let lists = try_join_all(
            self.providers
                .drivers()
                .map(|(_, driver)| driver.list_terminal_sessions()),
        )
        .await?;
        Ok(lists
            .into_iter()
            .flatten()
            .map(|entry| entry.session)
            .collect())
    }

    // Each driver's sessions typed in a terminal in the drivers' order, read together.
    async fn read_terminal_sessions(&self) -> Vec<DriverTerminalSessions<'_>> {
        join_all(
            self.providers
                .drivers()
                .map(|(provider, driver)| async move {
                    let (in_service, standalone) = tokio::join!(
                        driver.list_terminal_sessions(),
                        driver.list_standalone_terminal_sessions(),
                    );
                    DriverTerminalSessions {
                        provider,
                        in_service,
                        standalone,
                    }
                }),
        )
        .await
    }

    /// Resolve a run's binding directly. The session's current lead may have changed.
    pub(crate) fn conversation_for_run(
        &self,
        reader: &rusqlite::Connection,
        session: SessionId,
        binding: &sidekicks_session::run::read::RunProvider,
    ) -> Result<Option<SessionId>, SessionDirectoryError> {
        let Some(binding) =
            sidekicks_provider::runtime_binding::store::read_binding(reader, &binding.binding_id)?
        else {
            return Ok(None);
        };
        let folder = read_working_folder(reader, &session)?;
        Ok(Conversation::of_binding(
            &self.providers,
            &binding,
            distribution_place(folder.place.as_ref()),
        )
        .map(|(conversation, _)| conversation.reference))
    }

    fn saved_lead(
        reader: &rusqlite::Connection,
        id: SessionId,
        providers: &ProviderRegistry,
        damage: &DamagedFromSequenceReader,
    ) -> Result<Option<SavedLead>, SessionDirectoryError> {
        let bound = session_read_bound(damage, &id, None);
        let Some(snapshot) = read_lead_binding_on(reader, &id, bound, None, true)? else {
            return Ok(None);
        };
        let scope = if let Some(binding) = &snapshot.binding {
            let folder = read_working_folder(reader, &id)?;
            Conversation::of_binding(
                providers,
                binding,
                distribution_place(folder.place.as_ref()),
            )
        } else {
            None
        };
        Ok(Some(SavedLead { snapshot, scope }))
    }

    /// The saved lead with its provider-qualified address, without reading unrelated terminals.
    pub(crate) fn addressed_lead(
        &self,
        reader: &rusqlite::Connection,
        id: SessionId,
    ) -> Result<Option<(LeadBinding, SessionId)>, SessionDirectoryError> {
        if !sidekicks_session::service::SessionService::holds_session_on(reader, id)? {
            return Ok(None);
        }
        let Some(saved) = Self::saved_lead(
            reader,
            id,
            &self.providers,
            self.read_damaged_from_sequence.as_ref(),
        )?
        else {
            return Ok(None);
        };
        Ok(saved
            .scope
            .map(|(conversation, _)| (saved.snapshot, conversation.reference)))
    }

    // The hosted sessions with a lead, each with its lead's provider and model, in one read.
    async fn read_hosted_sessions(&self) -> Result<Vec<HostedSession>, SessionDirectoryError> {
        let providers = Arc::clone(&self.providers);
        let damage = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let reader = &*snapshot;
                let rows = reader
                    .prepare_cached(&HOSTED_SESSIONS_SQL)?
                    .query_map([], |row| {
                        Ok((
                            text_column(row, 0, |text| SessionId::new(&text))?,
                            row.get::<_, Option<String>>(1)?,
                            text_column(row, 2, closed_word::<SessionState>)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut sessions = Vec::with_capacity(rows.len());
                for (id, name, state, project, title) in rows {
                    let Some(SavedLead { snapshot, scope }) =
                        Self::saved_lead(reader, id, &providers, &*damage)?
                    else {
                        continue;
                    };
                    let lead = snapshot.lead;
                    let conversation = scope.map(|(conversation, _)| conversation);
                    sessions.push(HostedSession {
                        id,
                        ownership_issue: (snapshot.binding.is_some() && conversation.is_none())
                            .then_some(OwnershipIssue::Unverified),
                        conversation,
                        name,
                        title,
                        state,
                        project,
                        provider: lead.binding.provider_name,
                        model: lead.binding.model_id.as_str().to_owned(),
                    });
                }
                Ok::<_, SessionDirectoryError>(sessions)
            })
            .await
    }
}

impl SessionDirectoryLookup for SessionDirectory {
    /// Titles and addresses for matches, in directory order. Fails as [`Self::read_entries`] does.
    fn sessions_named(
        &self,
        target: String,
    ) -> BoxFuture<'_, Result<Vec<DirectoryMatch>, Box<dyn Error + Send + Sync>>> {
        async move {
            let listing = self.read_entries().await?;
            identity::require_unique_reference(
                listing.unread.is_empty(),
                listing.entries.iter().any(|entry| entry.id == target),
            )?;
            Ok(listing
                .entries
                .into_iter()
                .filter(|entry| entry.matches_id(&target) || entry.matches_name(&target))
                .map(|entry| DirectoryMatch {
                    name: entry.label().to_owned(),
                    id: entry.id,
                })
                .collect())
        }
        .boxed()
    }
}

// The project name a session typed in a terminal in `folder` reads under, as a project there would
// be named.
fn folder_project_name(folder: &Path) -> String {
    project_name_of(folder).as_str().to_owned()
}

impl SessionOrigin {
    /// Whether a person typed the session in a terminal.
    pub(crate) fn is_typed_in_terminal(&self) -> bool {
        !matches!(self, Self::Hosted)
    }
}

// The lead of an unlisted caller has not started yet.
fn caller_unlisted() -> String {
    "This session cannot be acted on until its first turn starts.".to_owned()
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;

    use futures::FutureExt as _;
    use sidekicks_agent::tools::session::SessionReference;
    use sidekicks_agent::tools::session::errors::{SharedNameHolder, shared_name};
    use sidekicks_agent::tools::session::wait::not_waiting_self;
    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::session::controls::methods::{
        TerminalProviderSession, TerminalProviderSessionState,
    };
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_contracts::wire::text::ComposedText;
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::contract::params_and_results::{
        SharedTerminalSession, StandaloneTerminalActivity, StandaloneTerminalSession,
    };
    use sidekicks_provider::driver::session_messages::no_session_named;
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_provider::driver::test_registry::registry_of_first_providers;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, insert_lead, test_session_id,
    };

    use super::{
        CallerReference, SessionDirectory, SessionDirectoryEntry, SessionOrigin, SessionState,
        UnreadTerminalSessions, caller_unlisted, resolve_session_reference,
    };
    use crate::daemon::schema::schema_parts;

    fn provider(index: usize) -> ProviderId {
        STAND_IN_PROVIDERS[index].provider_id()
    }

    fn entry(id: &str, name: &str, project: &str) -> SessionDirectoryEntry {
        SessionDirectoryEntry {
            id: id.to_owned(),
            has_record: true,
            conversation: None,
            ownership_issue: None,
            name: Some(name.to_owned()),
            preview: None,
            provider: provider(0),
            model: None,
            project: Some(project.to_owned()),
            folder: None,
            computer: Arc::from("this Mac"),
            is_archived: false,
            origin: SessionOrigin::Hosted,
        }
    }

    fn reference(text: &str) -> SessionReference {
        SessionReference::new(text.to_owned()).expect("a valid reference")
    }

    #[test]
    fn a_reference_resolves_by_the_first_row_it_matches_the_caller_first() {
        let caller = test_session_id();
        let caller_id = caller.to_string();
        let builder_id = test_session_id().to_string();
        let entries = vec![
            entry(&caller_id, "planner", "shop-api"),
            entry(&builder_id, "builder", "shop-api"),
            entry("s-2c07", "builder", "docs"),
            entry("s-77aa", "solo", "docs"),
            // A session named like another's id, which the id reaches before the name.
            entry("s-9e10", &builder_id, "docs"),
        ];
        let resolve = |text: &str, caller_reference| {
            resolve_session_reference(&entries, &[], &caller, &reference(text), caller_reference)
                .map(|entry| entry.id.clone())
        };
        let waits = CallerReference::Refused(not_waiting_self);

        // The caller, by its id or a name only it has, is refused where the tool cannot act on
        // it, before the id row would answer it.
        assert_eq!(resolve(&caller_id, waits), Err(not_waiting_self("planner")));
        assert_eq!(resolve("planner", waits), Err(not_waiting_self("planner")));
        // Elsewhere the caller resolves like any session.
        assert_eq!(
            resolve(&caller_id, CallerReference::AnySession),
            Ok(caller_id.clone())
        );
        // An id is matched before a name that spells it.
        assert_eq!(resolve(&builder_id, waits), Ok(builder_id.clone()));
        // `this` names the caller only where the tool reads it so.
        assert_eq!(
            resolve("this", CallerReference::ThisNamesCaller),
            Ok(caller_id)
        );
        assert_eq!(resolve("this", waits), Err(no_session_named("this")));
        // A caller the directory does not list is named by its id, never as a name no one has.
        let unlisted = test_session_id();
        assert_eq!(
            resolve_session_reference(
                &entries,
                &[],
                &unlisted,
                &reference("this"),
                CallerReference::ThisNamesCaller,
            )
            .map(|entry| entry.id.clone()),
            Err(caller_unlisted())
        );
        // A name one session has resolves; one two share is refused with both, never picked.
        assert_eq!(resolve("solo", waits), Ok("s-77aa".to_owned()));
        assert_eq!(
            resolve("builder", CallerReference::AnySession),
            Err(shared_name(
                "builder",
                &[
                    SharedNameHolder {
                        name: "builder",
                        id: &builder_id,
                        project: "shop-api",
                    },
                    SharedNameHolder {
                        name: "builder",
                        id: "s-2c07",
                        project: "docs",
                    },
                ],
            ))
        );
        // An address is a name no session has, as is any other unknown name.
        assert_eq!(
            resolve("uds:/tmp/claude.sock", waits),
            Err(no_session_named("uds:/tmp/claude.sock"))
        );
        assert_eq!(
            resolve("reviewer", waits),
            Err(no_session_named("reviewer"))
        );
    }

    #[tokio::test]
    async fn the_directory_names_the_sessions_of_every_provider() {
        let database = TestDatabase::new(schema_parts());
        // The daemon's own open creates the file and its schema, which every later read needs.
        let reader = database.opener()().expect("the test creates its database");
        reader
            .execute(
                "INSERT INTO local_machine (singleton, machine_id, owner_user_id, name, minted_at)
                 VALUES (1, ?1, ?2, 'this Mac', ?3)",
                [
                    mint_uuid_v7().to_string(),
                    mint_uuid_v7().to_string(),
                    WireInstant::now().as_str().to_owned(),
                ],
            )
            .expect("the test records this machine");
        let planner: SessionId = test_session_id();
        insert_session_row(&reader, planner.text().as_str(), Some("planner"), None);
        insert_lead(&database, planner, STAND_IN_PROVIDERS[0].id);
        let archived: SessionId = test_session_id();
        insert_session_row(&reader, archived.text().as_str(), Some("reviewer"), None);
        insert_lead(&database, archived, STAND_IN_PROVIDERS[1].id);
        reader
            .execute(
                "UPDATE sessions SET state = 'archived' WHERE id = ?1",
                [archived.text().as_str()],
            )
            .expect("the test archives the session");
        // Killed by dropping the purge condition, which would list a session being deleted.
        let purged: SessionId = test_session_id();
        insert_session_row(&reader, purged.text().as_str(), Some("purged"), None);
        insert_lead(&database, purged, STAND_IN_PROVIDERS[0].id);
        reader
            .execute(
                "UPDATE sessions SET state = ?2 WHERE id = ?1",
                [
                    purged.text().as_str(),
                    <&'static str>::from(SessionState::PurgeRequested),
                ],
            )
            .expect("the test marks the session purged");

        // Killed by a failed terminal list failing the lookup, read as empty and left untold, or
        // dropping the driver's other list.
        let standalone_id = test_session_id();
        let shared_id = test_session_id();
        let mut first = MockProviderDriver::new();
        first.expect_list_terminal_sessions().returning(|| {
            async {
                Err(DriverError::Internal(Box::new(io::Error::other(
                    "starting",
                ))))
            }
            .boxed()
        });
        first
            .expect_list_standalone_terminal_sessions()
            .returning(move || {
                async move {
                    Ok(vec![StandaloneTerminalSession {
                        reference: standalone_id,
                        distribution: None,
                        process_id: None,
                        id: "s-typed".to_owned(),
                        name: None,
                        folder: Some(PathBuf::from("/work/tax")),
                        activity: StandaloneTerminalActivity::Working,
                    }])
                }
                .boxed()
            });
        let mut second = MockProviderDriver::new();
        second.expect_list_terminal_sessions().returning(move || {
            async move {
                // An unnamed session, listed by its first message, which no reference reaches.
                Ok(vec![SharedTerminalSession {
                    reference: shared_id,
                    session: TerminalProviderSession {
                        provider: provider(1),
                        name: ComposedText::new("fix the flaky test".to_owned()).expect("a name"),
                        is_named: false,
                        thread_id: ComposedText::new("thread-1".to_owned()).expect("an id"),
                        state: TerminalProviderSessionState::Idle,
                        folder: Some(
                            FilesystemPath::new("/work/shop-api".to_owned()).expect("a folder"),
                        ),
                        model: Some(ComposedText::new("gpt-5.5".to_owned()).expect("a model")),
                    },
                }])
            }
            .boxed()
        });
        second
            .expect_list_standalone_terminal_sessions()
            .returning(|| async { Ok(Vec::new()) }.boxed());
        let directory = SessionDirectory {
            pool: Arc::new(DatabaseReadPool::new(database.path(), 8)),
            providers: Arc::new(registry_of_first_providers(vec![
                Arc::new(first),
                Arc::new(second),
            ])),
            read_damaged_from_sequence: Arc::new(|_: &SessionId| None),
        };

        let listing = directory.read_entries().await.expect("the directory reads");
        assert_eq!(
            listing.unread,
            [UnreadTerminalSessions {
                cause: format!(
                    "{}'s sessions typed in a terminal could not be read: the provider driver \
                     failed: starting",
                    STAND_IN_PROVIDERS[0].name
                ),
            }]
        );
        let facts: Vec<_> = listing
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.id.as_str(),
                    entry.name.as_deref(),
                    entry.preview.as_deref(),
                    entry.provider.clone(),
                    entry.model.as_deref(),
                    entry.project.as_deref(),
                    entry.folder.as_deref().and_then(|folder| folder.to_str()),
                    &*entry.computer,
                    entry.is_archived,
                    entry.origin.clone(),
                )
            })
            .collect();
        let planner_id = planner.to_string();
        let archived_id = archived.to_string();
        assert_eq!(
            facts,
            vec![
                (
                    planner_id.as_str(),
                    Some("planner"),
                    None,
                    provider(0),
                    Some("test-model"),
                    None,
                    None,
                    "this Mac",
                    false,
                    SessionOrigin::Hosted,
                ),
                (
                    archived_id.as_str(),
                    Some("reviewer"),
                    None,
                    provider(1),
                    Some("test-model"),
                    None,
                    None,
                    "this Mac",
                    true,
                    SessionOrigin::Hosted,
                ),
                (
                    standalone_id.text().as_str(),
                    None,
                    None,
                    provider(0),
                    None,
                    Some("tax"),
                    Some("/work/tax"),
                    "this Mac",
                    false,
                    SessionOrigin::OnItsOwn(StandaloneTerminalActivity::Working),
                ),
                (
                    shared_id.text().as_str(),
                    None,
                    Some("fix the flaky test"),
                    provider(1),
                    Some("gpt-5.5"),
                    Some("shop-api"),
                    Some("/work/shop-api"),
                    "this Mac",
                    false,
                    SessionOrigin::SharedService(TerminalProviderSessionState::Idle),
                ),
            ]
        );
    }
}
