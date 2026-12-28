//! Account-pinned capture and re-open of the provider's complete native thread tree.

mod references;
mod rollout;

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::PathBuf;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_platforms::wsl::host_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::import::transfer::{
    ConversationTransfer, MAX_NATIVE_FILES, NativeHistory, NativeSource, NativeTarget,
    PreparedHistory,
};
use sidekicks_provider::spawned_version::to_binding_version_carriers;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_workspace::wsl::distribution_place;
use uuid::Uuid;

use super::record::{RecordedItems, visit_turns};
use crate::DESCRIPTOR;
use crate::app_server_protocol::{THREAD_LIST_METHOD, THREAD_READ_METHOD, ThreadReadParams};
use crate::auth_status::history_scope;
use crate::delivery::rows::item_type;
use crate::lifecycle::{CodexDriver, internal};
use crate::service::home::{CodexConversationHome, CodexHomeKind};
use crate::service::supervisor::CodexService;
use crate::session::establishment::mcp_read::CodexCall;
use crate::thread::ancestry::{CodexInternalThread, ThreadListing, read_thread_list_page};
use crate::thread::view::{
    CodexThreadFile, CodexThreadStatus, read_thread, read_thread_file, request_thread_file,
};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Thread {
    id: Uuid,
    parent: Option<Uuid>,
    replay: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Child {
    id: Uuid,
    parent_thread_id: Option<String>,
    thread_source: Option<String>,
}

impl ConversationTransfer for CodexDriver {
    fn capture(
        &self,
        source: NativeSource,
        root: PathBuf,
    ) -> BoxFuture<'_, Result<NativeHistory, DriverError>> {
        Box::pin(async move {
            let original = Uuid::try_parse(&source.native).map_err(internal)?;
            let guest = self
                .registry
                .account_guest(source.place.as_ref(), Some(&source.account))
                .await?;
            let home = CodexConversationHome::checked(&source.runtime_metadata)?;
            let service = self
                .parts()?
                .establishment
                .start_service(&source.account, home, guest)
                .await?;
            let connection = service.connection()?;
            let call = CodexCall::new(&service, &source.account, &connection)?;
            let _payer = call.hold()?;
            let build = build(&service)?;
            let scope = history_scope(&connection).await?;
            let files = threads(&connection, original, source.place.as_ref()).await?;
            let home = service.home().codex_home.clone();
            let initial_scope = scope.clone();
            let (files, history) = run_on_blocking_thread(move || {
                let records = files
                    .iter()
                    .map(|(thread, _)| serde_json::to_string(thread))
                    .collect::<Result<Vec<_>, _>>()?;
                let history =
                    NativeHistory::new(DESCRIPTOR.provider_id(), &build, original, records)?;
                rollout::capture(&home, &root, &files, &initial_scope)?;
                Ok((files, history))
            })
            .await
            .map_err(internal)?;
            if threads(&connection, original, source.place.as_ref()).await? != files
                || history_scope(&connection).await? != scope
            {
                return Err(internal(invalid()));
            }
            call.check()?;
            Ok(history)
        })
    }

    fn prepare(
        &self,
        history: NativeHistory,
        target: NativeTarget,
        root: PathBuf,
    ) -> BoxFuture<'_, Result<PreparedHistory, DriverError>> {
        Box::pin(async move {
            let account = target.account.clone();
            let guest = self
                .registry
                .account_guest(target.place.as_ref(), Some(&account))
                .await?;
            let service = self
                .parts()?
                .establishment
                .start_service(&account, CodexConversationHome::Account, guest.clone())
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
            let folder = self.registry.capability_folder(guest.as_deref()).await?;
            let (prepared, folder) = run_on_blocking_thread(move || {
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
                let ids = NativeTarget::identities(&root, files.len())?;
                let mut prepared = PreparedHistory::new(target, &home, ids[0], build, Map::new())?;
                for (thread, id) in files.iter().zip(&ids) {
                    if thread.replay.len() != 64
                        || !thread.replay.bytes().all(|byte| byte.is_ascii_hexdigit())
                        || prepared
                            .replay
                            .insert(id.to_string(), thread.replay.clone())
                            .is_some()
                    {
                        return Err(invalid());
                    }
                    prepared
                        .references
                        .insert(thread.id.to_string(), id.to_string());
                }
                rollout::prepare(&root, &files, &ids, &scope, &mut prepared)?;
                prepared.preview(&root, &folder)?;
                Ok((prepared, folder))
            })
            .await
            .map_err(internal)?;
            folder.verify().await?;
            // Read through the destination binary before cutover, with its own
            // private index and no copied login, project configuration or turn.
            let held = self
                .registry
                .hold_read_service(folder, guest.as_ref(), CodexHomeKind::CapabilityRead)
                .await?;
            let preview = &prepared;
            let result = held
                .access(|service| async move {
                    let connection = service.connection()?;
                    verify_replay(&service, &connection, preview).await
                })
                .await;
            let released = held.release().await;
            result?;
            released?;
            for id in prepared.replay.keys() {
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
        root: PathBuf,
    ) -> BoxFuture<'_, Result<PlacedPath, DriverError>> {
        Box::pin(async move {
            let account = prepared.target.account.clone();
            let guest = self
                .registry
                .account_guest(prepared.target.place.as_ref(), Some(&account))
                .await?;
            let service = self
                .parts()?
                .establishment
                .start_service(&account, CodexConversationHome::Account, guest)
                .await?;
            let connection = service.connection()?;
            let call = CodexCall::new(&service, &account, &connection)?;
            let _payer = call.hold()?;
            let build = build(&service)?;
            let scope = history_scope(&connection).await?;
            let home = service.home().codex_home.clone();
            let prepared = run_on_blocking_thread(move || {
                rollout::check_owner(&root, &prepared, &scope)?;
                prepared.publish(&root, &home, &build)?;
                Ok(prepared)
            })
            .await
            .map_err(internal)?;
            verify_replay(&service, &connection, &prepared).await?;
            call.check()?;
            Ok(prepared.home)
        })
    }
}

async fn verify_replay(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    prepared: &PreparedHistory,
) -> Result<(), DriverError> {
    if build(service)? != prepared.spawned_version() {
        return Err(internal(invalid()));
    }
    for (id, proof) in &prepared.replay {
        let path = thread_path(
            connection,
            id,
            prepared.target.place.as_ref(),
            Some(&prepared.native),
        )
        .await?;
        let key = Uuid::try_parse(id).map_err(internal)?;
        if path
            != service
                .home()
                .codex_home
                .join(rollout::relative(key).map_err(internal)?)
            || *proof != replay(connection, id).await?
        {
            return Err(internal(invalid()));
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
) -> Result<Vec<(Thread, PathBuf)>, DriverError> {
    let mut parents = BTreeMap::new();
    let id = lead.to_string();
    for archived in [false, true] {
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        loop {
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
                if child.id == lead
                    || parents
                        .insert(child.id, Uuid::try_parse(&parent).map_err(internal)?)
                        .is_some()
                    || parents.len() >= MAX_NATIVE_FILES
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
    let mut tree = BTreeMap::from([(lead, None)]);
    tree.extend(parents.iter().map(|(&id, &parent)| (id, Some(parent))));
    check_tree(lead, &tree).map_err(internal)?;
    let mut files = Vec::with_capacity(parents.len() + 1);
    for id in std::iter::once(lead).chain(parents.keys().copied()) {
        let native = id.to_string();
        let path = thread_path(connection, &native, place, None).await?;
        let replay = replay(connection, &native).await?;
        files.push((
            Thread {
                id,
                parent: parents.get(&id).copied(),
                replay,
            },
            path,
        ));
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
async fn replay(connection: &CodexAppServerConnection, id: &str) -> Result<String, DriverError> {
    let mut hash = Sha256::new();
    visit_turns(connection, id, async |turn: RecordedItems| {
        hash.update((turn.id.len() as u64).to_le_bytes());
        hash.update(turn.id.as_bytes());
        hash.update((turn.items.len() as u64).to_le_bytes());
        for item in &turn.items {
            let kind = item_type(item).ok_or_else(|| internal(invalid()))?;
            hash.update((kind.len() as u64).to_le_bytes());
            hash.update(kind.as_bytes());
            // Message text is independent of provider-assigned IDs and local file references.
            if let Some(text) = item.get("text").and_then(serde_json::Value::as_str) {
                hash.update((text.len() as u64).to_le_bytes());
                hash.update(text.as_bytes());
            }
            if let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) {
                for text in parts.iter().filter_map(|value| value["text"].as_str()) {
                    hash.update((text.len() as u64).to_le_bytes());
                    hash.update(text.as_bytes());
                }
            }
        }
        Ok(())
    })
    .await?;
    Ok(base16ct::lower::encode_string(&hash.finalize()))
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
