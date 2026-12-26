//! A plan handed to a fresh session: the record its verdict writes of what it fixed, the fresh
//! session's birth under the id the verdict fixed, and its finish.
//!
//! - The birth runs the create's own steps in the planning session's project, or in the planning
//!   chat's folder, which it never makes anew, and names the session after the plan's first
//!   heading. It never binds or activates the session.
//! - The finish, under the create's key, binds the session in the folder its create recorded (the
//!   mount's root once that folder is no longer a live tree of the mount), has the daemon's
//!   seeding port write the planning transcript's file and the seed plan, and activates it at the
//!   verdict's level in mode `build`, each failure naming its step. Nothing else finishes a
//!   session a hand-off names.
//! - The daemon's start hands each hand-off whose seed no run has taken to the port, which takes
//!   the plan's lock and then runs the finish, so the plan's lock is always taken before the key.

use std::borrow::Cow;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Weak};

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, Row, named_params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::plan::{PlanFreshSession, PlanHandOffStep, PlanId};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::driver::methods::ProviderLeadReadResponse;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId};
use sidekicks_contracts::run::queue::{PlanMessageKind, QueueItemState};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::resolver::{credential_guard, current_account_guard};
use sidekicks_provider::driver::session_control::{StartingLevel, permission_level_not_offered};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_workspace::project::records::session_project_sql;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};
use tokio::sync::SetOnceError;

use crate::changes::session_name_of;
use crate::create::provisioning::{SessionFinishFailure, failed_at, finish_failure};
use crate::create::{CreateTarget, SessionCreateError, SessionCreation};
use crate::directory::provider_port::run_folder_guard;
use crate::queue_store::plan_message::plan_message_item_sql;
use crate::run::agent::{lead_binding_guard, read_lead_revision};

use super::destination::level_guard;
use super::lead::current_lead_account;

const INSERT_HAND_OFF_SQL: &str = "INSERT INTO session_hand_offs
  (session_id, client_idempotency_key, plan_id, planning_session_id, lead, permission_level,
   title, device_id)
  VALUES (@sessionId, @key, @planId, @planningSessionId, @lead, @permissionLevel, @title,
          @deviceId)";

/// SQL matching a hand-off whose seed has not been admitted, including one handed back.
pub fn seed_not_admitted_sql(hand_off: &str) -> String {
    let seed_kind = format!("'{}'", <&'static str>::from(PlanMessageKind::Seed));
    format!(
        "NOT EXISTS (
            SELECT 1 FROM queue_items AS item
            WHERE item.session_id = {hand_off}.session_id AND item.state = '{admitted}'
              AND {seed}
        )",
        admitted = <&'static str>::from(QueueItemState::Admitted),
        seed = plan_message_item_sql("item", &format!("{hand_off}.plan_id"), &seed_kind),
    )
}

static REQUEST_END: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE session_hand_offs SET end_requested = 1 WHERE session_id = @sessionId AND {}",
        seed_not_admitted_sql("session_hand_offs"),
    )
});

/// Makes withdrawal durable alongside an archive, close or purge mark.
pub fn request_hand_off_end_statement(session_id: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(&REQUEST_END),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: None,
    }
}

static DELETE_UNSEEDED_HAND_OFF_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM session_hand_offs WHERE session_id = @sessionId AND {}",
        seed_not_admitted_sql("session_hand_offs")
    )
});

const HAS_HAND_OFF_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM session_hand_offs WHERE session_id = @sessionId)";

// Every hand-off, in the columns `hand_off_of_row` reads.
const SELECT_HAND_OFFS_SQL: &str = "SELECT session_id, client_idempotency_key, plan_id,
        planning_session_id, lead, permission_level, title, device_id
   FROM session_hand_offs";

static SELECT_BY_SESSION_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{SELECT_HAND_OFFS_SQL} WHERE session_id = ?1"));

static SELECT_HAND_OFF_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{SELECT_HAND_OFFS_SQL}\n  WHERE client_idempotency_key = @key"));

// Every hand-off in order, those whose fresh session was made in one project when `@projectId`
// names it.
static SELECT_HAND_OFFS_IN_ORDER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_HAND_OFFS_SQL}
  WHERE (@projectId IS NULL
     OR session_id IN (SELECT session_id FROM session_create_requests
                        WHERE project_id = @projectId))
    AND (seed_queued = 0 OR end_requested = 1)
    AND {}
  ORDER BY session_id",
        seed_not_admitted_sql("session_hand_offs")
    )
});

// The planning session's project, including its create record only while the project exists.
static SELECT_PLANNING_PROJECT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", session_project_sql("@sessionId")));

/// What a plan's verdict fixed for the fresh session it hands the plan to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHandOff {
    /// The fresh session, under the id the verdict fixed.
    pub session_id: SessionId,
    /// The key of the fresh session's create: its id as a client UUID.
    pub client_idempotency_key: ClientUuid,
    /// The plan handed off.
    pub plan_id: PlanId,
    /// The session the plan was made in.
    pub planning_session_id: SessionId,
    /// The model selection made at the pivot.
    pub lead: HandOffLead,
    /// The level the fresh session starts at.
    pub permission_level: PermissionLevel,
    /// The plan's first heading, which names the fresh session.
    pub title: String,
    /// The device whose verdict handed the plan off.
    pub device_id: DeviceId,
}

/// The exact checkout and installation used to resolve a new lead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HandOffFolder {
    pub(super) mount: RepoMountId,
    pub(super) place: Option<Place>,
    pub(super) path: PathBuf,
}

/// A copied lead keeps its model. A provider default belongs to one account and folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum HandOffLead {
    /// The planning lead's settings, without its account pin.
    Inherited(SessionLead),
    /// A model the destination provider selected for its then-current account.
    Default {
        /// The selected model.
        lead: SessionLead,
        /// The location whose project settings were read.
        folder: HandOffFolder,
        /// The account whose settings were read.
        account: ProviderAccountId,
        /// The credential revision at the time of the read.
        generation: CredentialGeneration,
    },
}

impl HandOffLead {
    /// The provider and model fixed by this selection.
    pub fn selected(&self) -> &SessionLead {
        match self {
            Self::Inherited(lead) | Self::Default { lead, .. } => lead,
        }
    }
}

/// The same choices the picker previews and the verdict checks before its pivot.
pub struct HandOffDestination {
    /// The lead to store for birth and recovery.
    pub lead: HandOffLead,
    /// The current account's levels in the destination folder.
    pub settings: ProviderLeadReadResponse,
    /// A chat shares its managed mount.
    pub chat_mount: Option<RepoMountId>,
    source: SessionId,
    /// The source revision and account that produced the preview.
    guards: Vec<WriteStatement>,
    account: ProviderAccountId,
    generation: CredentialGeneration,
}

impl HandOffDestination {
    /// Refuse an unsupported choice. The returned statements must guard the pivot.
    pub fn guards(&self, choice: &PlanFreshSession) -> Result<Vec<WriteStatement>, DomainError> {
        let offered = |level| {
            StartingLevel::is_available(
                level,
                &self.settings.modes,
                self.settings.sandbox_unavailable_reason.is_none(),
            )
        };
        if !offered(choice.level) {
            return Err(permission_level_not_offered(choice.level));
        }
        if choice.fallback_for.is_some_and(offered) {
            return Err(DomainError::new(
                "The original level is available. Choose the fresh session again.",
                RefusalCode::SessionChangeRefused,
            ));
        }
        let mut guards = self.guards.clone();
        guards.push(level_guard(
            self.source,
            choice.fallback_for.unwrap_or(choice.level),
        ));
        guards.push(credential_guard(
            &self.account,
            self.generation,
            choice.level == PermissionLevel::Reviewed,
        ));
        Ok(guards)
    }
}

/// The daemon's part of a hand-off's finish: the writes into the fresh session that need the
/// plan's stored bytes and the planning session's log, and the finish of a hand-off a stop left,
/// which takes the plan's lock before the create's key. The daemon sets it once with
/// [`SessionCreation::set_hand_off_seeding`]; a finish that finds it unset or dropped fails with
/// [`SessionCreateError::HandOffSeeding`], since skipping it would activate a fresh session that
/// has no seed plan.
pub trait HandOffSeeding: Send + Sync {
    /// Writes the planning session's transcript into a file of the fresh session, skipped when
    /// the file is already there. Fails as the read or the write fails.
    fn write_transcript_file<'a>(
        &'a self,
        hand_off: &'a SessionHandOff,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Writes the plan into the fresh session as its seed plan, once for the session and the
    /// plan. Fails as the write fails.
    fn write_seed_plan<'a>(
        &'a self,
        hand_off: &'a SessionHandOff,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Finishes a hand-off a stop left whose seed no run has taken, under the plan's lock: its
    /// end when the fresh session is gone, else the steps it has not done. Fails as a step fails.
    fn finish_hand_off(
        &self,
        hand_off: SessionHandOff,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// The daemon's end of a hand-off whose fresh session goes before a run admitted its seed, so the
/// plan waits again for its verdict. The fresh session's archive, its close, its purge mark and the
/// birth's `project.notFound` refusal call it.
pub trait HandOffEnding: Send + Sync {
    /// Ends the hand-off of `fresh_session_id` under its plan's lock while no run admitted its
    /// seed: it withdraws the seed's item first, then ends the plan's hold, the plan waiting again;
    /// a hand-off already ended, or whose seed a run took, is left as it is. Fails as the read or
    /// the write fails.
    fn end_hand_off(
        &self,
        fresh_session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// A hand-off's finish that stopped, with the step it stopped at.
#[derive(Debug, thiserror::Error)]
#[error("the hand-off's {} step did not finish", <&'static str>::from(.step))]
pub struct HandOffStepFailure {
    /// The step that did not finish.
    pub step: PlanHandOffStep,
    /// Why.
    #[source]
    pub failure: SessionCreateError,
}

/// The seeding port read while it is unset, or after the daemon's side of it was dropped.
#[derive(Debug, thiserror::Error)]
#[error("the hand-off seeding port is not set")]
struct HandOffSeedingUnset;

/// What a hand-off's birth reads in one go: its record, where the planning session works and the
/// project the fresh session is made in, `None` for a chat.
struct HandOffBirth {
    hand_off: SessionHandOff,
    planning_folder: SessionWorkingFolder,
    project_id: Option<ProjectId>,
    payer: RegisteredAccount,
}

/// The insert of `hand_off`'s record, for the write that settles the plan's verdict.
pub fn record_hand_off_statement(hand_off: &SessionHandOff) -> WriteStatement {
    let lead = serde_json::to_string(&hand_off.lead).expect("a session lead serializes to JSON");
    WriteStatement {
        sql: Cow::Borrowed(INSERT_HAND_OFF_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", hand_off.session_id.text().as_str()),
            text_binding("@key", hand_off.client_idempotency_key.as_str()),
            text_binding("@planId", hand_off.plan_id.text().as_str()),
            text_binding(
                "@planningSessionId",
                hand_off.planning_session_id.text().as_str(),
            ),
            text_binding("@lead", &lead),
            text_binding("@permissionLevel", hand_off.permission_level.into()),
            text_binding("@title", &hand_off.title),
            text_binding("@deviceId", hand_off.device_id.as_str()),
        ]),
        expected_row_count: None,
    }
}

/// Whether `fresh_session_id` holds a hand-off row, read on `reader`. Fails as SQLite does.
pub fn has_hand_off(reader: &Connection, fresh_session_id: &SessionId) -> rusqlite::Result<bool> {
    reader.prepare_cached(HAS_HAND_OFF_SQL)?.query_row(
        named_params! { "@sessionId": fresh_session_id.text().as_str() },
        |row| row.get(0),
    )
}

/// The delete of `fresh_session_id`'s hand-off row, for the write that ends the hand-off; it
/// refuses the write when no row is left or a run admitted the hand-off's seed.
pub fn delete_unseeded_hand_off_statement(fresh_session_id: &SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_UNSEEDED_HAND_OFF_SQL.as_str()),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            fresh_session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// The hand-off whose fresh session's create runs under `key`, read on `reader`; `None` for a key
/// no hand-off holds. Fails for a stored row that does not read, its lead among them.
pub fn read_hand_off(
    reader: &Connection,
    key: &ClientUuid,
) -> rusqlite::Result<Option<SessionHandOff>> {
    reader
        .prepare_cached(&SELECT_HAND_OFF_SQL)?
        .query_row(named_params! { "@key": key.as_str() }, hand_off_of_row)
        .optional()
}

/// The hand-off to a fresh session, including one whose birth has not committed yet.
pub fn read_hand_off_by_session(
    reader: &Connection,
    fresh_session_id: SessionId,
) -> rusqlite::Result<Option<SessionHandOff>> {
    reader
        .prepare_cached(&SELECT_BY_SESSION_SQL)?
        .query_row([fresh_session_id.text().as_str()], hand_off_of_row)
        .optional()
}

impl SessionCreation {
    /// Forgets a withdrawn seed when the planning session is already gone and has no log to
    /// append to. A late admission or an already-removed hand-off needs no change.
    pub async fn forget_orphaned_hand_off(
        &self,
        session_id: SessionId,
    ) -> Result<(), SessionCreateError> {
        let mut statement = delete_unseeded_hand_off_statement(&session_id);
        statement.sql.to_mut().push_str(
            " AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = session_hand_offs.planning_session_id)"
        );
        statement.expected_row_count = None;
        self.writer.write(vec![statement]).await?;
        Ok(())
    }

    /// Checks the destination against the current account before any part of a hand-off is
    /// written. A chat also needs a hold on the existing managed folder.
    pub async fn hand_off_destination(
        &self,
        session_id: SessionId,
        read_bound: i64,
        provider: &ProviderId,
    ) -> Result<HandOffDestination, SessionCreateError> {
        let target = provider.clone();
        let ((planning, sequence), folder, payer) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let planning = read_lead_revision(&snapshot, &session_id, read_bound)?
                    .ok_or_else(|| session_not_found(&session_id))?;
                let payer = current_lead_account(&snapshot, &target)?;
                Ok::<_, SessionCreateError>((
                    planning,
                    planning_folder(&snapshot, session_id)?,
                    payer,
                ))
            })
            .await?;
        let account = payer.account_id.clone();
        let generation = payer.credential_generation;
        let driver = self.lead_driver(planning.agent_id, provider)?;
        let same_provider = planning.binding.provider_name == *provider;
        let inherited = same_provider.then(|| super::session_lead(&planning.binding));
        let (source, folder_guard) = self.checked_planning_folder(session_id, &folder).await?;
        let (lead, reading) = self
            .read_initial_lead(
                &payer,
                source.place.clone(),
                source.path.clone(),
                inherited,
                None,
            )
            .await?;
        self.check_destination_model(
            driver.as_ref(),
            session_id,
            planning.agent_id,
            &lead,
            &payer,
            Some(&reading),
        )
        .await?;
        let mut settings = reading.response;
        self.check_lead(planning.agent_id, &lead, driver.as_ref())
            .await?;
        let chat_mount = (folder.shape == SessionShape::Chat).then_some(source.mount);
        let selection = if same_provider {
            HandOffLead::Inherited(lead)
        } else {
            HandOffLead::Default {
                lead,
                folder: source,
                account: account.clone(),
                generation,
            }
        };
        if !payer
            .health
            .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated)
        {
            settings
                .modes
                .retain(|level| *level != PermissionLevel::Reviewed);
        }
        Ok(HandOffDestination {
            lead: selection,
            source: session_id,
            settings,
            chat_mount,
            guards: vec![
                lead_binding_guard(&session_id, sequence, read_bound),
                folder_guard,
                current_account_guard(&account, provider),
            ],
            account,
            generation,
        })
    }

    async fn checked_planning_folder(
        &self,
        session_id: SessionId,
        folder: &SessionWorkingFolder,
    ) -> Result<(HandOffFolder, WriteStatement), SessionCreateError> {
        let (Some(repository), Some(root)) = (&folder.repository, &folder.working_folder) else {
            return Err(DomainError::new(
                "The planning session's folder is no longer attached.",
                RefusalCode::RepoMountNotFound,
            )
            .with_detail(json!({ "sessionId": session_id }))
            .into());
        };
        let path = self
            .workspaces
            .check_binding(repository.repo_mount_id, Some(root))
            .await?;
        Ok((
            HandOffFolder {
                mount: repository.repo_mount_id,
                path,
                place: folder.place.clone(),
            },
            run_folder_guard(session_id, folder.place.as_ref(), root),
        ))
    }

    /// Hands the creation the daemon's seeding port, once, while the daemon wires its services and
    /// before its start pass. Fails with the handle when one was handed already.
    pub fn set_hand_off_seeding(
        &self,
        seeding: Weak<dyn HandOffSeeding>,
    ) -> Result<(), SetOnceError<Weak<dyn HandOffSeeding>>> {
        self.hand_off_seeding.set(seeding)
    }

    /// The seeding port; fails with [`SessionCreateError::HandOffSeeding`] while it is unset or
    /// once the daemon's side of it was dropped.
    pub(super) fn hand_off_seeding(&self) -> Result<Arc<dyn HandOffSeeding>, SessionCreateError> {
        self.hand_off_seeding
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| SessionCreateError::HandOffSeeding(Box::new(HandOffSeedingUnset)))
    }

    /// Hands the seeding port's `finish_hand_off` every hand-off whose seed no run has taken,
    /// those whose fresh session was made in `project_id` when it names one, holding no key, so
    /// the port takes the plan's lock before the key. Answers each hand-off's outcome, a port
    /// unset or failing as [`SessionCreateError::HandOffSeeding`]; fails as the read fails.
    pub(super) async fn hand_unseeded_hand_offs_to_port(
        &self,
        project_id: Option<ProjectId>,
    ) -> Result<Vec<Result<(), SessionFinishFailure>>, SessionCreateError> {
        let hand_offs = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionCreateError>(query_unseeded_hand_offs(reader, project_id)?)
            })
            .await?;
        let mut outcomes = Vec::new();
        for hand_off in hand_offs {
            let session_id = hand_off.session_id;
            let handed = match self.hand_off_seeding() {
                Ok(seeding) => seeding
                    .finish_hand_off(hand_off)
                    .await
                    .map_err(SessionCreateError::HandOffSeeding),
                Err(unset) => Err(unset),
            };
            outcomes.push(handed.map_err(|failure| finish_failure(session_id, failure)));
        }
        Ok(outcomes)
    }

    /// Finishes the fresh session of the hand-off whose create ran under `key`, the whole finish in
    /// a task of its own under the key, answering the state it reads after: `active` once
    /// activated, `provisioning` with nothing bound while its project is still cloning, and as it
    /// reads for a session no longer `provisioning`. Binds it in its create's folder, or at the
    /// mount's root once that folder is no longer a live tree of the mount; has the seeding port
    /// write the planning transcript's file and the seed plan while it is still `provisioning`;
    /// then activates it at the hand-off's level in mode `build`. A session whose hand-off ended
    /// is finished as any create, at its driver's starting level. Each failure names its step:
    /// `birth` refusing `session.notFound` for a key that made no session, `bind`, `transcriptFile`
    /// and `seedPlan` for the port, unset as [`SessionCreateError::HandOffSeeding`], and
    /// `activation`. The key's task ending with no answer fails at `bind`, the finish's first
    /// step.
    pub async fn finish_handed_off(
        self: &Arc<Self>,
        key: ClientUuid,
    ) -> Result<SessionState, HandOffStepFailure> {
        let creation = Arc::clone(self);
        let held_key = key.clone();
        self.key_lock
            .run_held(
                key.clone(),
                async move { creation.finish_handed_off_held(&held_key).await },
                move |answer: &Result<SessionState, HandOffStepFailure>| match answer {
                    Ok(_) => tracing::info!(
                        client_idempotency_key = key.as_str(),
                        "a hand-off's finish ended after its caller stopped waiting"
                    ),
                    Err(error) => tracing::error!(
                        client_idempotency_key = key.as_str(),
                        error = error as &(dyn Error + 'static),
                        "a hand-off's finish failed after its caller stopped waiting"
                    ),
                },
            )
            .await
            .map_err(failed_at(PlanHandOffStep::Bind))?
    }

    // The finish `finish_handed_off` describes, run while its key is held.
    async fn finish_handed_off_held(
        &self,
        key: &ClientUuid,
    ) -> Result<SessionState, HandOffStepFailure> {
        let Some(recorded) = self
            .read_recorded(key.clone())
            .await
            .map_err(failed_at(PlanHandOffStep::Birth))?
        else {
            return Err(failed_at(PlanHandOffStep::Birth)(
                hand_off_session_not_found(key),
            ));
        };
        if recorded.state != SessionState::Provisioning {
            return Ok(recorded.state);
        }
        let read_key = key.clone();
        let hand_off = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionCreateError>(read_hand_off(reader, &read_key)?)
            })
            .await
            .map_err(failed_at(PlanHandOffStep::Birth))?;
        let session = &recorded.session;
        // Only after the hand-off ended does its row go.
        let Some(hand_off) = hand_off else {
            return self.finish_at_starting_level(session).await;
        };
        if !self
            .bind_session(session)
            .await
            .map_err(failed_at(PlanHandOffStep::Bind))?
        {
            return Ok(SessionState::Provisioning);
        }
        let seeding = self
            .hand_off_seeding()
            .map_err(failed_at(PlanHandOffStep::TranscriptFile))?;
        seeding
            .write_transcript_file(&hand_off)
            .await
            .map_err(SessionCreateError::HandOffSeeding)
            .map_err(failed_at(PlanHandOffStep::TranscriptFile))?;
        seeding
            .write_seed_plan(&hand_off)
            .await
            .map_err(SessionCreateError::HandOffSeeding)
            .map_err(failed_at(PlanHandOffStep::SeedPlan))?;
        self.activate_at_level(
            session,
            Some(hand_off.permission_level),
            Some(SessionMode::Build),
        )
        .await
        .map_err(failed_at(PlanHandOffStep::Activation))
    }

    /// Births the fresh session of the hand-off whose create runs under `key`: `session.created`
    /// under the id the verdict fixed, in `provisioning`, with the create's record, in the planning
    /// session's project at its folder (or the planning chat's folder), on the lead's provider's
    /// current account, named after the plan's first heading. A key that already made its session
    /// answers at once, leaving it as it reads; the birth runs whole in a task of its own under the
    /// key. Refuses `session.notFound` for a key no hand-off holds or a planning session gone,
    /// `project.notFound` for a planning project forgotten, and as `create` refuses for the lead,
    /// its account, its provider turned off for new sessions and the project's folder.
    pub async fn create_handed_off(
        self: &Arc<Self>,
        key: ClientUuid,
    ) -> Result<(), SessionCreateError> {
        let creation = Arc::clone(self);
        let held_key = key.clone();
        self.key_lock
            .run_held(
                key.clone(),
                async move { creation.create_handed_off_held(&held_key).await },
                move |answer: &Result<(), SessionCreateError>| match answer {
                    Ok(()) => tracing::info!(
                        client_idempotency_key = key.as_str(),
                        "a hand-off's birth finished after its caller stopped waiting"
                    ),
                    Err(error) => tracing::error!(
                        client_idempotency_key = key.as_str(),
                        error = error as &(dyn Error + 'static),
                        "a hand-off's birth failed after its caller stopped waiting"
                    ),
                },
            )
            .await?
    }

    // The birth `create_handed_off` describes, run while its key is held.
    async fn create_handed_off_held(&self, key: &ClientUuid) -> Result<(), SessionCreateError> {
        if let Some(recorded) = self.read_recorded(key.clone()).await? {
            if recorded.session.session_id.text().as_str() != key.as_str() {
                return Err(hand_off_session_not_found(key).into());
            }
            return Ok(());
        }
        let read_key = key.clone();
        let HandOffBirth {
            hand_off,
            planning_folder,
            project_id,
            payer,
        } = self
            .reads
            .read(ReadLength::Short, move |reader| {
                read_hand_off_birth(reader, &read_key)
            })
            .await?;
        // A copied lead keeps the planning checkout. A new default must
        // resolve in the mount held for the fresh session.
        let owner = match &hand_off.lead {
            HandOffLead::Inherited(_) => hand_off.planning_session_id,
            HandOffLead::Default { .. } => hand_off.session_id,
        };
        let mount = self.read_session_mount(owner, project_id).await?;
        let mut directory = planning_folder.working_folder.clone();
        let mut folder_guards = Vec::new();
        let place = match &mount {
            Some(selected) => {
                folder_guards.push(selected.guard(owner, project_id));
                if directory
                    .as_deref()
                    .is_some_and(|path| selected.names_default(path))
                {
                    directory = None;
                }
                selected.place.clone()
            }
            None => match project_id {
                Some(id) => self.read_project_place(id).await?,
                None => return Err(SessionCreateError::ChatWithoutMount { session_id: owner }),
            },
        };
        let mut replacement = None;
        if let HandOffLead::Default {
            account,
            generation,
            folder,
            ..
        } = &hand_off.lead
        {
            let selected = mount.ok_or_else(|| {
                let project = project_id.expect("only a cloning project can lack a mount");
                super::project_folder_not_attached(project)
            })?;
            let destination = self.hand_off_folder(selected, &mut directory).await?;
            if account != &payer.account_id
                || *generation != payer.credential_generation
                || *folder != destination
            {
                replacement = Some(
                    self.read_initial_lead(&payer, destination.place, destination.path, None, None)
                        .await?,
                );
            }
        }
        let lead = replacement
            .as_ref()
            .map_or_else(|| hand_off.lead.selected(), |(lead, _)| lead);
        let target = CreateTarget {
            use_provider_model: false,
            key,
            lead,
            permission_level: None,
            session_mode: None,
            shape: planning_folder.shape,
            project_id,
            execution_mode: ExecutionMode::BoundRoot,
            group_id: None,
            directory: directory.map(|path| path.to_string_lossy().into_owned()),
        };
        let (mut new_session, account) = self
            .prepare_birth(target, hand_off.session_id, None)
            .await?;
        // A blank title leaves the session for the naming pass to name after its first exchange.
        new_session.name = session_name_of(&hand_off.title)
            .expect("a plan's title holds no NUL, and the name is cut to its bound");
        new_session.place = place;
        if account.provider_account_id != payer.account_id {
            return Err(SessionCreateError::LeadAccountChanged);
        }
        if let Some((_, reading)) = &replacement {
            let driver = self.lead_driver(new_session.agent.agent_id, &payer.provider)?;
            self.check_destination_model(
                driver.as_ref(),
                hand_off.planning_session_id,
                new_session.agent.agent_id,
                lead,
                &payer,
                Some(reading),
            )
            .await?;
        }
        let guard = credential_guard(
            &payer.account_id,
            payer.credential_generation,
            hand_off.permission_level == PermissionLevel::Reviewed,
        );
        if let (Some(root), Some(_)) =
            (&planning_folder.working_folder, &planning_folder.repository)
        {
            folder_guards.push(run_folder_guard(
                hand_off.planning_session_id,
                planning_folder.place.as_ref(),
                root,
            ));
        }
        self.append_created_once(&new_session, account, Some(guard), folder_guards)
            .await?;
        Ok(())
    }
}

// A stopped birth or seed needs another attempt. A stopped withdrawal must finish first.
fn query_unseeded_hand_offs(
    reader: &Connection,
    project_id: Option<ProjectId>,
) -> rusqlite::Result<Vec<SessionHandOff>> {
    let project = project_id.map(|project_id| project_id.text().as_str().to_owned());
    reader
        .prepare_cached(&SELECT_HAND_OFFS_IN_ORDER_SQL)?
        .query_map(named_params! { "@projectId": project }, hand_off_of_row)?
        .collect()
}

fn hand_off_of_row(row: &Row<'_>) -> rusqlite::Result<SessionHandOff> {
    Ok(SessionHandOff {
        session_id: text_column(row, 0, |text| SessionId::new(&text))?,
        client_idempotency_key: text_column(row, 1, closed_word::<ClientUuid>)?,
        plan_id: text_column(row, 2, |text| PlanId::new(&text))?,
        planning_session_id: text_column(row, 3, |text| SessionId::new(&text))?,
        lead: text_column(row, 4, |text| serde_json::from_str::<HandOffLead>(&text))?,
        permission_level: text_column(row, 5, closed_word::<PermissionLevel>)?,
        title: row.get(6)?,
        device_id: text_column(row, 7, closed_word::<DeviceId>)?,
    })
}

fn planning_folder(
    reader: &Connection,
    planning_session_id: SessionId,
) -> Result<SessionWorkingFolder, SessionCreateError> {
    read_working_folder(reader, &planning_session_id).map_err(|error| match error {
        WorkingFolderReadError::Refused(refusal) => SessionCreateError::Refused(refusal),
        WorkingFolderReadError::Database(database) => SessionCreateError::Row(database),
    })
}

// The hand-off `key` holds, its planning session's working folder and the project the fresh
// session is made in, read in one snapshot.
fn read_hand_off_birth(
    reader: &Connection,
    key: &ClientUuid,
) -> Result<HandOffBirth, SessionCreateError> {
    let snapshot = reader.unchecked_transaction()?;
    let Some(hand_off) = read_hand_off(&snapshot, key)? else {
        return Err(hand_off_session_not_found(key).into());
    };
    let planning_session_id = hand_off.planning_session_id;
    let planning_folder = planning_folder(&snapshot, planning_session_id)?;
    let project_id = match planning_folder.shape {
        SessionShape::Chat => None,
        SessionShape::Project => {
            let project = snapshot
                .prepare_cached(&SELECT_PLANNING_PROJECT_SQL)?
                .query_row(
                    named_params! { "@sessionId": planning_session_id.text().as_str() },
                    |row| optional_text_column(row, 0, |text| ProjectId::new(&text)),
                )?;
            Some(project.ok_or_else(|| {
                DomainError::new(
                    "The planning session's project is no longer here.",
                    RefusalCode::ProjectNotFound,
                )
                .with_detail(json!({ "sessionId": planning_session_id }))
            })?)
        }
    };
    Ok(HandOffBirth {
        payer: current_lead_account(&snapshot, &hand_off.lead.selected().provider_name)?,
        hand_off,
        planning_folder,
        project_id,
    })
}

// `session.notFound` for the fresh session a hand-off's key names, which it does not hold.
fn hand_off_session_not_found(key: &ClientUuid) -> DomainError {
    DomainError::session_not_found(
        "This daemon holds no such session.",
        json!({ "sessionId": key }),
    )
}

#[cfg(test)]
mod tests;
