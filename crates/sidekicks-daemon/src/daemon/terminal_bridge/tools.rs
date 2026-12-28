//! Each terminal owns a separate installation on the daemon's callback host. Neither an entry
//! secret nor a pending call can be used from another process or distribution.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lru::LruCache;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_agent::tools::group::{AgentTool, AgentToolGroup};
use sidekicks_agent::tools::session::{self, rules::SHARED_RULES};
use sidekicks_agent::tools::tasks;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{ParentProcess, ProcessRecord, Spawner, read_parent_process};
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_provider::callback_tools::host::{CallbackToolHost, CallbackToolSpawnRequest};
use sidekicks_provider::callback_tools::spawn_binding::{
    CallbackToolSpawnBinding, bind_callback_tools_for_spawn,
};
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolResult, TerminalCaller,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use super::overview::HOLD;
use super::{Caller, Failure, Reply, internal};

/// A process can vanish without a final hook. Keep only recent registrations.
const RECENT_TERMINALS: usize = 512;
const ABANDONED_AFTER: Duration = Duration::from_secs(30);

/// The provider session in the terminal and its current working directory.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub(super) struct Start {
    provider: ProviderId,
    session_id: SessionId,
    cwd: FilesystemPath,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Started<'a> {
    entry: &'a str,
    tools: &'a [SessionCallbackTool],
    instructions: &'static str,
}

/// A call the provider has put through the model tool permission check.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub(super) struct Run {
    entry: String,
    name: FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>,
    arguments: Map<String, Value>,
    tool_call_id: ToolCallId,
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "String")]
    permission_mode: Option<String>,
}

/// A continuation of one admitted call, scoped to the entry that started it.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub(super) struct Wait {
    entry: String,
    pending: String,
}

struct Entry {
    owner: Caller,
    session: SessionId,
    folder: PathBuf,
    provider: ProviderId,
    host: Arc<CallbackToolHost>,
    binding: CallbackToolSpawnBinding,
    tools: Vec<AgentTool>,
    calls: Mutex<HashMap<String, Pending>>,
}

struct Pending {
    task: AbortOnDropHandle<CallbackToolResult>,
    expiry: AbortOnDropHandle<()>,
    permit: OwnedSemaphorePermit,
}

/// The daemon's shared tool host and its bounded terminal registrations.
pub(super) struct Tools {
    spawner: Spawner,
    reads: Arc<DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
    host: Arc<CallbackToolHost>,
    offered: &'static [AgentTool],
    entries: Mutex<LruCache<blake3::Hash, Arc<Entry>>>,
    capacity: Arc<Semaphore>,
}

impl Tools {
    /// Uses the same listing and executor as a hosted conversation.
    pub(super) fn new(
        spawner: Spawner,
        reads: Arc<DatabaseReadPool>,
        providers: Arc<ProviderRegistry>,
        host: Arc<CallbackToolHost>,
        offered: &'static [AgentTool],
    ) -> Self {
        Self {
            spawner,
            reads,
            providers,
            host,
            offered,
            entries: Mutex::new(LruCache::new(
                NonZeroUsize::new(RECENT_TERMINALS).expect("the cache has room"),
            )),
            capacity: Arc::new(Semaphore::new(MAX_CALLS_IN_FLIGHT)),
        }
    }

    // The authenticated caller may be the provider itself or its tool host. The nearest
    // listed process owns the call. Neither a supplied native id nor a shared folder proves it.
    async fn terminal_owner(
        &self,
        owner: &Caller,
        provider: &ProviderId,
    ) -> Result<(SessionId, SessionId), Failure> {
        let sessions = self
            .providers
            .lookup(provider)
            .map_err(internal)?
            .list_standalone_terminal_sessions()
            .await
            .map_err(internal)?;
        let entries = sessions
            .iter()
            .filter(|session| session.distribution == owner.place);
        let pids: Vec<u32> = entries
            .clone()
            .filter_map(|entry| entry.process_id)
            .collect();
        let pid = match &owner.place {
            Some(place) => {
                super::wsl::terminal_process(&self.spawner, place, &owner.process, &pids).await
            }
            None => terminal_process(owner.process.clone(), pids).await,
        }
        .map_err(internal)?
        .ok_or_else(Failure::forbidden)?;
        let mut matches = entries.filter(|session| session.process_id == Some(pid));
        let session = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or_else(Failure::forbidden)?;
        let native = SessionId::new(&session.id).map_err(|error| {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "the terminal owner has an invalid session id"
            );
            Failure::forbidden()
        })?;
        Ok((native, session.reference))
    }

    /// Issues a process-bound entry without replacing a hosted session's registry.
    pub(super) async fn start(&self, owner: Caller, request: Start) -> Reply {
        let Start {
            provider,
            session_id,
            cwd,
        } = request;
        let descriptor = self
            .providers
            .descriptor(&provider)
            .map_err(|error| Failure(StatusCode::BAD_REQUEST, error.to_string()))?;
        if descriptor.terminal_tool_level.is_none() || !descriptor.callback_tools_asked {
            return Err(Failure::forbidden());
        }
        let (native, reference) = self.terminal_owner(&owner, &provider).await?;
        if native != session_id {
            return Err(Failure::forbidden());
        }
        let session_id = reference;
        let hosted = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(session_exists(
                    reader,
                    &session_id,
                )?)
            })
            .await
            .map_err(internal)?;
        if hosted {
            return Err(Failure::forbidden());
        }
        let mut tools = AgentToolGroup::session(self.offered, Some(descriptor)).tools;
        tools.retain(|tool| {
            session::TOOLS
                .iter()
                .chain(tasks::TOOLS.iter())
                .any(|known| known.description.name == tool.description.name)
        });
        let host = Arc::new(self.host.for_agent());
        let mut binding = bind_callback_tools_for_spawn(
            &host,
            CallbackToolSpawnRequest {
                session_id,
                provider: provider.clone(),
                requested_tools: tools.iter().map(AgentTool::callback_tool).collect(),
                provider_registration_unavailable: None,
            },
        );
        let Some(listed) = binding.take_listing() else {
            return Err(Failure::forbidden());
        };
        let token = BearerToken::mint().map_err(internal)?.text();
        let answer = Json(Started {
            entry: &token,
            tools: &listed,
            instructions: SHARED_RULES,
        })
        .into_response();
        let entry = Entry {
            owner,
            session: session_id,
            folder: PathBuf::from(cwd.as_str()),
            provider,
            host,
            binding,
            tools,
            calls: Mutex::default(),
        };
        let mut entries = lock(&self.entries);
        if let Some(previous) = entries.iter().find_map(|(key, prior)| {
            (prior.session == session_id && prior.owner == entry.owner).then_some(*key)
        }) {
            entries.pop(&previous);
        }
        entries.put(blake3::hash(token.as_bytes()), Arc::new(entry));
        Ok(answer)
    }

    fn entry(&self, owner: &Caller, token: &str) -> Result<Arc<Entry>, Failure> {
        lock(&self.entries)
            .get(&blake3::hash(token.as_bytes()))
            .filter(|entry| &entry.owner == owner)
            .cloned()
            .ok_or_else(|| Failure(StatusCode::GONE, "This terminal entry has ended.".into()))
    }

    /// Checks the registered tool and its arguments before calling the shared dispatcher.
    pub(super) async fn run(&self, owner: Caller, request: Run) -> Reply {
        let entry = self.entry(&owner, &request.entry)?;
        let (conversation, reference) = self.terminal_owner(&owner, &entry.provider).await?;
        if reference != entry.session {
            return Err(Failure::forbidden());
        }
        let tool = entry
            .tools
            .iter()
            .find(|tool| tool.description.name == request.name.as_str())
            .ok_or_else(Failure::forbidden)?;
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID identifies a run");
        if let Some(fault) = (tool.received_fault)(&request.arguments).map_err(internal)? {
            return result(
                entry
                    .host
                    .refuse_invalid_arguments(
                        entry.session,
                        run_id,
                        request.name,
                        request.tool_call_id,
                        &fault,
                    )
                    .await,
            );
        }
        let permit = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|error| Failure(StatusCode::TOO_MANY_REQUESTS, error.to_string()))?;
        let descriptor = self
            .providers
            .descriptor(&entry.provider)
            .map_err(internal)?;
        let level = descriptor
            .terminal_tool_level
            .and_then(|read| read(request.permission_mode.as_deref()?))
            .unwrap_or(PermissionLevel::Readonly);
        let invocation = CallbackToolInvocation {
            standing: None,
            terminal: Some(TerminalCaller {
                process: owner.process,
                conversation,
                provider: entry.provider.clone(),
                folder: entry.folder.clone(),
                place: owner.place,
                level,
            }),
            browser: None,
            tool_name: request.name,
            arguments: request.arguments,
            tool_call_id: request.tool_call_id,
            session_id: entry.session,
            run_id,
        };
        let pending = BearerToken::mint().map_err(internal)?.text().to_string();
        let task = AbortOnDropHandle::new(tokio::spawn((entry.binding.dispatcher())(invocation)));
        entry.answer(pending, task, permit).await
    }

    /// Resumes waiting without ever dispatching the tool a second time.
    pub(super) async fn wait(&self, owner: &Caller, request: Wait) -> Reply {
        let entry = self.entry(owner, &request.entry)?;
        let call = lock(&entry.calls)
            .remove(&request.pending)
            .ok_or_else(|| Failure(StatusCode::GONE, "This tool call has ended.".into()))?;
        drop(call.expiry);
        entry.answer(request.pending, call.task, call.permit).await
    }
}

/// Run in the caller's process namespace. Stop at the nearest listed process,
/// even when its registry names more than one session.
pub(super) async fn terminal_process(
    caller: ProcessRecord,
    pids: Vec<u32>,
) -> std::io::Result<Option<u32>> {
    run_on_blocking_thread(move || {
        let Some(mut process) = caller.pin()? else {
            return Ok(None);
        };
        // Bound the walk even if a platform reports a cycle.
        for _ in 0..64 {
            if pids.contains(&process.id()) {
                return Ok(process.record()?.map(|_| process.id()));
            }
            let ParentProcess::Pinned(parent) = read_parent_process(&process)? else {
                return Ok(None);
            };
            process = parent;
        }
        Ok(None)
    })
    .await
    .map_err(std::io::Error::from)
}

impl Entry {
    async fn answer(
        self: &Arc<Self>,
        pending: String,
        mut task: AbortOnDropHandle<CallbackToolResult>,
        permit: OwnedSemaphorePermit,
    ) -> Reply {
        if let Ok(done) = timeout(HOLD, &mut task).await {
            return result(done.map_err(internal)?);
        }
        let owner = Arc::downgrade(self);
        let key = pending.clone();
        let expiry = AbortOnDropHandle::new(tokio::spawn(async move {
            tokio::time::sleep(ABANDONED_AFTER).await;
            if let Some(entry) = owner.upgrade() {
                lock(&entry.calls).remove(&key);
            }
        }));
        lock(&self.calls).insert(
            pending.clone(),
            Pending {
                task,
                expiry,
                permit,
            },
        );
        Ok(Json(serde_json::json!({ "pending": pending })).into_response())
    }
}

fn result(answer: CallbackToolResult) -> Result<Response, Failure> {
    let text = match answer {
        CallbackToolResult::Completed { output, .. } => match output {
            Some(Value::String(text)) => text,
            Some(value) => value.to_string(),
            None => String::new(),
        },
        CallbackToolResult::Denied { error } | CallbackToolResult::Failed { error } => {
            return Err(Failure(
                StatusCode::UNPROCESSABLE_ENTITY,
                error.unwrap_or_else(|| "The call was not run.".into()),
            ));
        }
        CallbackToolResult::Mcp(response) => serde_json::to_string(&response).map_err(internal)?,
    };
    Ok(Json(serde_json::json!({"result": text})).into_response())
}
