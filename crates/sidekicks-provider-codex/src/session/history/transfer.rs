//! Capture and reopen the native thread tree on the selected conversation home.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::wsl::host_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::import::transfer::{
    ConversationTransfer, MAX_NATIVE_FILES, NativeGuard, NativeHistory, NativeSource, NativeStage,
    NativeTarget, PreparedHistory,
};
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_provider::spawned_version::to_binding_version_carriers;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_workspace::wsl::distribution_place;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::record::fold_turns;
use crate::DESCRIPTOR;
use crate::app_server_protocol::{THREAD_LIST_METHOD, THREAD_READ_METHOD, ThreadReadParams};
use crate::auth_status::{AccountScope, history_scope};
use crate::delivery::rows::item_type;
use crate::lifecycle::{CodexDriver, internal};
use crate::service::home::{CodexConversationHome, CodexHomeKind};
use crate::service::sqlite;
use crate::service::supervisor::CodexService;
use crate::session::establishment::mcp_read::CodexCall;
use crate::thread::ancestry::{CodexInternalThread, ThreadListing, read_thread_list_page};
use crate::thread::view::{
    CodexThreadFile, CodexThreadStatus, read_thread, read_thread_file, request_thread_file,
};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};

mod goals;
mod graph;
mod images;
mod references;
mod rollout;
mod scope;
mod writers;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Thread {
    id: Uuid,
    parent: Option<Uuid>,
    status: Option<graph::Status>,
    archived_at: Option<i64>,
    replay: String,
    #[serde(skip)]
    creator: graph::Creator,
    #[serde(skip)]
    goal: Option<goals::Goal>,
}

#[derive(Serialize, Deserialize)]
struct Proof {
    turns: String,
    goal: Option<goals::Goal>,
    parent: Option<String>,
    status: Option<graph::Status>,
    archived_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Child {
    id: Uuid,
    parent_thread_id: Option<String>,
    thread_source: Option<String>,
}

impl CodexDriver {
    async fn history_service(
        &self,
        account: &ProviderAccountId,
        place: Option<&Place>,
        home: CodexConversationHome,
    ) -> Result<Arc<CodexService>, DriverError> {
        let guest = self.registry.account_guest(place, Some(account)).await?;
        Ok(self
            .parts()?
            .establishment
            .start_service(account, home, guest)
            .await?)
    }
}

impl ConversationTransfer for CodexDriver {
    fn capture(
        &self,
        source: NativeSource,
        root: StoredTree,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(NativeHistory, NativeGuard), DriverError>> {
        Box::pin(async move {
            let root = NativeStage::new(root, cancel);
            root.check_cancel().map_err(internal)?;
            let original = Uuid::try_parse(&source.native).map_err(internal)?;
            let home = CodexConversationHome::checked(&source.runtime_metadata)?;
            // A sleeping thread's last charge can predate a switch. Select the shared
            // home through today's registration, then hold the login it actually serves.
            let account = match home {
                CodexConversationHome::Account => source.account,
                CodexConversationHome::Switching => {
                    read_current_account(&self.ports.provider_accounts, DESCRIPTOR.provider_id())
                        .await?
                }
            };
            let service = self
                .history_service(&account, source.place.as_ref(), home)
                .await?;
            let connection = service.connection()?;
            let served = service
                .provider_account_id()
                .ok_or_else(|| internal(invalid()))?;
            let call = CodexCall::new(&service, &served, &connection)?;
            let payer = call.hold()?;
            let build = build(&service)?;
            let scope = history_scope(&connection).await?;
            let database = sqlite::bound(&service, &connection)?;
            let files = threads(
                &connection,
                original,
                source.place.as_ref(),
                &root,
                database.clone(),
            )
            .await?;
            let home = service.home().codex_home.clone();
            let initial_scope = scope.clone();
            let held = root.clone();
            let (files, history, locks) = run_on_blocking_thread(move || {
                let locks = writers::acquire(&home, files.iter().map(|(thread, _)| thread.id))?;
                let records = files
                    .iter()
                    .map(|(thread, _)| serde_json::to_string(thread))
                    .collect::<Result<Vec<_>, _>>()?;
                let history =
                    NativeHistory::new(DESCRIPTOR.provider_id(), &build, original, records)?;
                rollout::capture(&home, &root, &files, &initial_scope)?;
                Ok((files, history, locks))
            })
            .await
            .map_err(internal)?;
            if threads(
                &connection,
                original,
                source.place.as_ref(),
                &held,
                database,
            )
            .await?
                != files
                || history_scope(&connection).await? != scope
            {
                return Err(internal(invalid()));
            }
            call.check()?;
            Ok((history, NativeGuard::new((locks, held, payer))))
        })
    }

    fn prepare(
        &self,
        history: NativeHistory,
        target: NativeTarget,
        root: StoredTree,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<PreparedHistory, DriverError>> {
        Box::pin(async move {
            let root = NativeStage::new(root, cancel);
            root.check_cancel().map_err(internal)?;
            let account = target.account.clone();
            let conversation = CodexConversationHome::for_pin(SessionAccountPin::for_binding(
                (!target.follow_current).then_some(&account),
            ));
            let service = self
                .history_service(&account, target.place.as_ref(), conversation)
                .await?;
            let connection = service.connection()?;
            let call = CodexCall::new(&service, &account, &connection)?;
            let _payer = call.hold()?;
            let build = build(&service)?;
            history
                .check(&DESCRIPTOR.provider_id(), &build)
                .map_err(internal)?;
            let scope = history_scope(&connection).await?;
            let home = service.home().codex_home.clone();
            let guest = &service.dependencies().guest;
            let database = sqlite::bound(&service, &connection)?;
            let (prepared, root) = run_on_blocking_thread(move || {
                let prepared =
                    transform(&root, &history, target, &home, build, conversation, &scope)?;
                goals::publish(&root, &database, &prepared, false)?;
                graph::publish(&root, &database, &prepared, false)?;
                Ok((prepared, root))
            })
            .await
            .map_err(internal)?;
            // Start empty. Codex indexes rollouts on startup even before thread/read.
            let folder = self.registry.capability_folder(guest.as_deref()).await?;
            let selection = folder.selection();
            let held = self
                .registry
                .hold_read_service(folder, guest.as_ref(), CodexHomeKind::CapabilityRead)
                .await?;
            let result = held
                .access(|service| async move {
                    let connection = service.connection()?;
                    sqlite::check_preview(&service, &connection, selection.host_path()).await?;
                    let (prepared, root) = run_on_blocking_thread(move || {
                        prepared.preview(&root, &selection)?;
                        Ok((prepared, root))
                    })
                    .await
                    .map_err(internal)?;
                    verify_replay(&service, &connection, &prepared, &root, false).await?;
                    Ok::<_, DriverError>((prepared, root))
                })
                .await;
            let released = held.release().await;
            let (prepared, root) = result?;
            released?;
            for id in prepared.replay.keys() {
                root.check_cancel().map_err(internal)?;
                if request_thread_file(&connection, id).await? != CodexThreadFile::Never {
                    return Err(internal(io::Error::from(io::ErrorKind::AlreadyExists)));
                }
            }
            call.check()?;
            Ok(prepared)
        })
    }

    fn activate(
        &self,
        prepared: PreparedHistory,
        root: StoredTree,
        payer: ProviderAccountId,
        repair: Option<NativeHistory>,
    ) -> BoxFuture<'_, Result<PlacedPath, DriverError>> {
        Box::pin(async move {
            let mut root = NativeStage::new(root, CancellationToken::new());
            let conversation = CodexConversationHome::checked(&prepared.runtime_metadata)?;
            let service = self
                .history_service(&payer, prepared.target.place.as_ref(), conversation)
                .await?;
            let connection = service.connection()?;
            let call = CodexCall::new(&service, &payer, &connection)?;
            let _payer = call.hold()?;
            let build = build(&service)?;
            let scope = history_scope(&connection).await?;
            let home = service.home().codex_home.clone();
            let database = sqlite::bound(&service, &connection)?;
            let (prepared, root, database, _locks) = run_on_blocking_thread(move || {
                let ids = prepared
                    .replay
                    .keys()
                    .map(|id| Uuid::try_parse(id).map_err(io::Error::other))
                    .collect::<io::Result<Vec<_>>>()?;
                let locks = writers::acquire(&home, ids)?;
                if let Some(history) = repair {
                    root.repair(&prepared);
                    if transform(
                        &root,
                        &history,
                        prepared.target.clone(),
                        &home,
                        build.clone(),
                        conversation,
                        &scope,
                    )? != prepared
                    {
                        return Err(invalid());
                    }
                }
                rollout::check_owner(&root, &prepared, &scope)?;
                prepared.publish(&root, &home, &build)?;
                graph::publish(&root, &database, &prepared, true)?;
                goals::publish(&root, &database, &prepared, true)?;
                Ok((prepared, root, database, locks))
            })
            .await
            .map_err(internal)?;
            verify_replay(&service, &connection, &prepared, &root, true).await?;
            let home = run_on_blocking_thread(move || {
                graph::verify(&database, &prepared)?;
                Ok(prepared.home)
            })
            .await
            .map_err(internal)?;
            call.check()?;
            Ok(home)
        })
    }
}

fn transform(
    root: &NativeStage,
    history: &NativeHistory,
    target: NativeTarget,
    home: &std::path::Path,
    build: SpawnedVersionBindingCarriers,
    conversation: CodexConversationHome,
    scope: &AccountScope,
) -> io::Result<PreparedHistory> {
    history.check(&DESCRIPTOR.provider_id(), &build)?;
    let files = history
        .records
        .iter()
        .map(|record| serde_json::from_str::<Thread>(record))
        .collect::<Result<Vec<_>, _>>()?;
    let tree: BTreeMap<_, _> = files
        .iter()
        .map(|thread| (thread.id, thread.parent))
        .collect();
    if tree.len() != files.len() || files[0].id != history.original {
        return Err(invalid());
    }
    check_tree(history.original, &tree)?;
    let branches = rollout::branch_count(root, files.len())?;
    let ids = NativeTarget::identities(root, files.len() + branches)?;
    let mut metadata = Map::new();
    conversation.keep_in(&mut metadata);
    let mut prepared = PreparedHistory::new(target, home, ids.clone(), build, metadata)?;
    for (thread, id) in files.iter().zip(&ids) {
        if thread.replay.len() != 64 || !thread.replay.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(invalid());
        }
        prepared
            .references
            .insert(thread.id.to_string(), id.to_string());
    }
    rollout::prepare(root, &files, &ids, scope, &mut prepared)?;
    Ok(prepared)
}

async fn verify_replay(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    prepared: &PreparedHistory,
    root: &NativeStage,
    activated: bool,
) -> Result<(), DriverError> {
    if build(service)? != prepared.spawned_version {
        return Err(internal(invalid()));
    }
    for (id, proof) in &prepared.replay {
        root.check_cancel().map_err(internal)?;
        let path = thread_path(
            connection,
            id,
            prepared.target.place.as_ref(),
            Some(&prepared.native),
        )
        .await?;
        let key = Uuid::try_parse(id).map_err(internal)?;
        let proof: Proof = serde_json::from_str(proof).map_err(internal)?;
        if path
            != service
                .home()
                .codex_home
                .join(rollout::relative(key, proof.archived_at.is_some()).map_err(internal)?)
            || proof.turns != replay(connection, id, root).await?
        {
            return Err(internal(invalid()));
        }
        if activated && proof.goal.is_some() && proof.archived_at.is_none() {
            goals::check(connection, id, proof.goal.as_ref()).await?;
        }
    }
    Ok(())
}

fn build(service: &CodexService) -> Result<SpawnedVersionBindingCarriers, DriverError> {
    let version = service
        .version_reading()
        .ok_or_else(|| internal(invalid()))?;
    Ok(to_binding_version_carriers(&version))
}

async fn threads(
    connection: &CodexAppServerConnection,
    lead: Uuid,
    place: Option<&Place>,
    root: &NativeStage,
    database: sqlite::Launch,
) -> Result<Vec<(Thread, PathBuf)>, DriverError> {
    let mut parents = BTreeMap::from([(lead, None)]);
    let mut archived_children = HashSet::new();
    let id = lead.to_string();
    for archived in [false, true] {
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        loop {
            root.check_cancel().map_err(internal)?;
            let page = read_thread_list_page(
                connection,
                cursor,
                ThreadListing::Descendants(&id, archived),
            )
            .await?;
            for raw in page.data {
                let child: Child = serde_json::from_str(raw.get()).map_err(internal)?;
                if CodexInternalThread::read(
                    child.thread_source.as_deref(),
                    child.parent_thread_id.as_deref(),
                )
                .is_some()
                {
                    continue;
                }
                let parent = child.parent_thread_id.ok_or_else(|| internal(invalid()))?;
                let parent = Uuid::try_parse(&parent).map_err(internal)?;
                if archived {
                    archived_children.insert(child.id);
                }
                if parents.insert(child.id, Some(parent)).is_some()
                    || parents.len() > MAX_NATIVE_FILES
                {
                    return Err(internal(invalid()));
                }
            }
            cursor = cursors.next(THREAD_LIST_METHOD, page.next_cursor)?;
            if cursor.is_none() {
                break;
            }
        }
    }
    check_tree(lead, &parents).map_err(internal)?;
    let mut files = Vec::with_capacity(parents.len());
    // A referenced child needs the byte offset in its already transformed parent.
    let mut children = BTreeMap::<Uuid, Vec<Uuid>>::new();
    for (&id, &parent) in &parents {
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut pending = VecDeque::from([lead]);
    while let Some(id) = pending.pop_front() {
        let parent = parents[&id];
        if let Some(children) = children.remove(&id) {
            pending.extend(children);
        }
        root.check_cancel().map_err(internal)?;
        let native = id.to_string();
        let path = thread_path(connection, &native, place, None).await?;
        if parent.is_some() && graph::archived(&path) != archived_children.contains(&id) {
            return Err(internal(invalid()));
        }
        let replay = replay(connection, &native, root).await?;
        files.push((
            Thread {
                id,
                parent,
                status: None,
                archived_at: None,
                replay,
                creator: graph::Creator::default(),
                goal: None,
            },
            path,
        ));
    }
    let stage = root.clone();
    let files = run_on_blocking_thread(move || {
        graph::read(&stage, &database, &mut files)?;
        goals::read(&stage, &database, &mut files)?;
        Ok(files)
    })
    .await
    .map_err(internal)?;
    for (thread, _) in &files {
        root.check_cancel().map_err(internal)?;
        // The native goal endpoint looks up only active rollout paths.
        if thread.archived_at.is_none() {
            goals::check(connection, &thread.id.to_string(), thread.goal.as_ref()).await?;
        }
    }
    Ok(files)
}

fn check_tree(lead: Uuid, parents: &BTreeMap<Uuid, Option<Uuid>>) -> io::Result<()> {
    if parents.get(&lead) != Some(&None) {
        return Err(invalid());
    }
    let mut rooted = HashSet::from([lead]);
    for &thread in parents.keys() {
        let mut path = HashSet::new();
        let mut id = thread;
        while !rooted.contains(&id) {
            if !path.insert(id) {
                return Err(invalid());
            }
            id = parents.get(&id).copied().flatten().ok_or_else(invalid)?;
        }
        rooted.extend(path);
    }
    Ok(())
}

async fn thread_path(
    connection: &CodexAppServerConnection,
    id: &str,
    place: Option<&Place>,
    expected_root: Option<&str>,
) -> Result<PathBuf, DriverError> {
    let params = ThreadReadParams {
        thread_id: id.to_owned(),
        include_turns: Some(false),
    };
    let reply = connection.request(THREAD_READ_METHOD, &params).await?;
    let view = read_thread(&reply, THREAD_READ_METHOD)?;
    if view.id != id
        || expected_root.is_some_and(|expected| expected != view.session_id)
        || !matches!(
            view.status,
            Some(CodexThreadStatus::NotLoaded | CodexThreadStatus::Idle)
        )
    {
        return Err(internal(invalid()));
    }
    let (_, path) = read_thread_file(&reply).ok_or_else(|| internal(invalid()))?;
    Ok(host_path(distribution_place(place), &path))
}

// New native thread IDs can change derived item IDs. Compare every turn ID and
// the complete sequence of projected item kinds in addition to the file digests.
async fn replay(
    connection: &CodexAppServerConnection,
    id: &str,
    root: &NativeStage,
) -> Result<String, DriverError> {
    fn append(hash: &mut Sha256, text: &str) {
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text.as_bytes());
    }
    let hash = fold_turns(
        connection,
        id,
        Some(root),
        Sha256::new(),
        |mut hash, turn| async move {
            root.check_cancel().map_err(internal)?;
            append(&mut hash, &turn.id);
            hash.update((turn.items.len() as u64).to_le_bytes());
            for item in &turn.items {
                let kind = item_type(item).ok_or_else(|| internal(invalid()))?;
                append(&mut hash, kind);
                // Message text is independent of provider-assigned IDs and local file references.
                if let Some(text) = item.get("text").and_then(serde_json::Value::as_str) {
                    append(&mut hash, text);
                }
                if let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) {
                    for text in parts.iter().filter_map(|value| value["text"].as_str()) {
                        append(&mut hash, text);
                    }
                }
            }
            Ok(hash)
        },
    )
    .await?;
    Ok(base16ct::lower::encode_string(&hash.finalize()))
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
