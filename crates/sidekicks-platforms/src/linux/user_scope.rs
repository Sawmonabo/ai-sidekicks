//! Transient scopes in systemd's user manager for lasting children and limited tool commands.

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::process::Stdio;

use futures_util::StreamExt as _;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::process::Command;
use zbus::Proxy;
use zbus::proxy::{Builder, CacheProperties, PropertyStream};
use zbus::zvariant::{Fd, OwnedObjectPath, Value};

use crate::linux::mount_info::MOUNT_INFO_PATH;
use crate::linux::process_containment::{own_cgroup_folder, unified_mount};
use crate::posix::memory::page_bytes;
use crate::{PinnedProcess, Spawner, ToolMemoryCap, pin_child_process, prepare_child_command};

// systemd's name, object and manager interface on the session bus, and the call that makes a unit.
pub(super) const SYSTEMD_SERVICE: &str = "org.freedesktop.systemd1";
pub(super) const SYSTEMD_OBJECT: &str = "/org/freedesktop/systemd1";
pub(super) const SYSTEMD_MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";
const START_TRANSIENT_UNIT_METHOD: &str = "StartTransientUnit";

// The job mode that fails the start rather than replace a job already queued for the unit.
const FAIL_JOB_MODE: &str = "fail";

/// Moves process `process_id` into a transient user scope of its own,
/// `app-sidekicks-lasting-<pid>.scope`, which systemd collects once the process ends. Fails with
/// the session bus's or systemd's error, as where no systemd user manager runs; the caller logs
/// it and goes on, the child then left in the daemon's cgroup.
pub async fn leave_daemon_scope(process_id: u32) -> io::Result<()> {
    let connection = zbus::Connection::session()
        .await
        .map_err(io::Error::other)?;
    let unit_name = format!("app-sidekicks-lasting-{process_id}.scope");
    let properties: Vec<(&str, Value<'_>)> = vec![
        ("PIDs", Value::from(vec![process_id])),
        (
            "Description",
            Value::from("A lasting child of the background service"),
        ),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    start_scope(&connection, &unit_name, properties).await
}

async fn start_scope(
    connection: &zbus::Connection,
    unit_name: &str,
    properties: Vec<(&str, Value<'_>)>,
) -> io::Result<()> {
    let auxiliary_units: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
    connection
        .call_method(
            Some(SYSTEMD_SERVICE),
            SYSTEMD_OBJECT,
            Some(SYSTEMD_MANAGER_INTERFACE),
            START_TRANSIENT_UNIT_METHOD,
            &(unit_name, FAIL_JOB_MODE, properties, auxiliary_units),
        )
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

/// Runs the same setup against a child held on a private pipe. A connected user bus alone
/// says nothing about whether the manager has a delegated memory controller.
pub(crate) async fn probe_memory_cap(spawner: &Spawner) -> io::Result<()> {
    let mut child = spawner
        .run(|| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "read -r line"])
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            prepare_child_command(&mut command, std::process::id());
            command.spawn()
        })
        .await??;
    let process = pin_child_process(child.id().expect("new child"))?;
    let cap = limit_command(process, 64 * 1024 * 1024).await;
    drop(child.stdin.take());
    let _status = child.wait().await?;
    if cap?.stopped.await? {
        return Err(io::Error::other(
            "the memory check itself ran out of memory",
        ));
    }
    Ok(())
}

/// Moves the admitted wrapper into its own limited scope before it forks. The manager call
/// stays outside the provider sandbox and the process descriptor rules out a reused id.
pub(crate) async fn limit_command(wrapper: PinnedProcess, bytes: u64) -> io::Result<ToolMemoryCap> {
    let connection = zbus::Connection::session()
        .await
        .map_err(io::Error::other)?;
    let manager = Proxy::new(
        &connection,
        SYSTEMD_SERVICE,
        SYSTEMD_OBJECT,
        SYSTEMD_MANAGER_INTERFACE,
    )
    .await
    .map_err(io::Error::other)?;
    manager
        .call_method("Subscribe", &())
        .await
        .map_err(io::Error::other)?;
    // A background descendant can still hold the scope after the wrapper's pid is reused.
    let name = format!(
        "app-sidekicks-tool-{}.scope",
        sidekicks_contracts::wire::id::mint_uuid_v7()
    );
    let properties = vec![
        (
            "PIDFDs",
            Value::from(vec![Fd::from(wrapper.descriptor.as_ref())]),
        ),
        ("MemoryMax", Value::from(bytes)),
        ("OOMPolicy", Value::from("kill")),
        // Keep the final result readable even if the entire group is killed in one instant.
        ("AddRef", Value::from(true)),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    start_scope(&connection, &name, properties).await?;
    let path: OwnedObjectPath = manager
        .call("GetUnit", &(name.as_str(),))
        .await
        .map_err(io::Error::other)?;
    let unit: Proxy<'static> = unit_proxy(&connection, path.clone())
        .await
        .map_err(io::Error::other)?;
    let mut states = unit.receive_property_changed::<String>("ActiveState").await;
    loop {
        match next_state(&mut states).await?.as_str() {
            "active" => break,
            "activating" | "inactive" => {}
            _ => return Err(io::Error::other("the tool scope did not start")),
        }
    }
    let mut owner = unit
        .receive_owner_changed()
        .await
        .map_err(io::Error::other)?;
    let events =
        tokio::task::spawn_blocking(move || verify_limit(&wrapper, &name, bytes)).await??;
    // SAFETY: the open cgroup file moves into the reactor and keeps the same descriptor
    // until the registration is dropped.
    let events = unsafe { AsyncFd::register_with_interest(events, Interest::PRIORITY) }?;
    let stopped = Box::pin(async move {
        let mut local_oom = Some(false);
        loop {
            let state = tokio::select! {
                biased;
                ready = events.ready(Interest::PRIORITY), if local_oom == Some(false) => {
                    ready?.clear_ready();
                    local_oom = read_local_oom(events.get_ref())?;
                    continue;
                }
                state = next_state(&mut states) => state?,
                _ = owner.next() => return Err(io::Error::other("the user manager changed")),
            };
            if matches!(state.as_str(), "inactive" | "failed") {
                let scope = Proxy::new(
                    &connection,
                    SYSTEMD_SERVICE,
                    path,
                    "org.freedesktop.systemd1.Scope",
                )
                .await
                .map_err(io::Error::other)?;
                let result = scope
                    .get_property::<String>("Result")
                    .await
                    .map_err(io::Error::other)?;
                // The manager also sees global OOM kills. Only this scope's own OOM
                // counter identifies pressure at this particular command's limit.
                return Ok(result == "oom-kill"
                    && (local_oom == Some(true)
                        || read_local_oom(events.get_ref())? == Some(true)));
            }
        }
    });
    Ok(ToolMemoryCap {
        group: None,
        stopped,
    })
}

async fn unit_proxy(
    connection: &zbus::Connection,
    path: OwnedObjectPath,
) -> zbus::Result<Proxy<'static>> {
    Builder::new(connection)
        .destination(SYSTEMD_SERVICE)?
        .path(path)?
        .interface("org.freedesktop.systemd1.Unit")?
        .cache_properties(CacheProperties::Yes)
        .build()
        .await
}

async fn next_state(states: &mut PropertyStream<'static, String>) -> io::Result<String> {
    let change = states.next().await.ok_or(io::ErrorKind::BrokenPipe)?;
    change.get().await.map_err(io::Error::other)
}

// systemd can accept MemoryMax without the controller that makes it effective.
fn verify_limit(wrapper: &PinnedProcess, name: &str, bytes: u64) -> io::Result<File> {
    let mounts = std::fs::read_to_string(MOUNT_INFO_PATH)?;
    let group = std::fs::read_to_string(format!("/proc/{}/cgroup", wrapper.id()))?;
    let folder = unified_mount(&mounts)
        .and_then(|mount| own_cgroup_folder(&mount, &group))
        .filter(|path| path.ends_with(name))
        .ok_or(io::ErrorKind::Unsupported)?;
    let actual = std::fs::read_to_string(folder.join("memory.max"))?;
    let page = page_bytes()?;
    if actual.trim().parse::<u64>().ok() != Some(bytes / page * page)
        || std::fs::read_to_string(folder.join("memory.oom.group"))?.trim() != "1"
        || wrapper.record()?.is_none()
    {
        return Err(io::Error::other(
            "the tool scope's memory limit was not installed",
        ));
    }
    let events = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(folder.join("memory.events.local"))?;
    if read_local_oom(&events)? != Some(false) {
        return Err(io::Error::other(
            "the new tool scope has no clean memory reading",
        ));
    }
    Ok(events)
}

// The kernel removes the file as the scope empties. An absent reading is never proof of a kill.
fn read_local_oom(events: &File) -> io::Result<Option<bool>> {
    let mut buffer = [0; 1024];
    let count = match events.read_at(&mut buffer, 0) {
        Ok(count) => count,
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENODEV | libc::ENOENT)) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let text = std::str::from_utf8(&buffer[..count]).map_err(io::Error::other)?;
    let counter = text
        .lines()
        .find_map(|line| line.strip_prefix("oom "))
        .ok_or(io::ErrorKind::InvalidData)?
        .parse::<u64>()
        .map_err(io::Error::other)?;
    Ok(Some(counter > 0))
}
