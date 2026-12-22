//! One memory limit per tool command, including descendants that outlive their parent.

use std::io;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::time::Duration;

use futures_util::future::BoxFuture;

#[cfg(target_os = "linux")]
use crate::linux::user_scope as platform;
#[cfg(target_os = "windows")]
use crate::windows::tool_memory_cap as platform;
use crate::{PinnedProcess, Spawner};

// A failed system service must not hold a wrapper indefinitely before its command starts.
#[cfg(any(target_os = "linux", target_os = "windows"))]
const SETUP_TIMEOUT: Duration = Duration::from_secs(3);

/// The launch instruction for the wrapper and the system's eventual result for this tree.
pub struct ToolMemoryCap {
    /// A group the launcher must join atomically at process creation, if not already inherited.
    pub group: Option<String>,
    /// True only on a memory stop. The wait lasts through the last descendant.
    pub stopped: BoxFuture<'static, io::Result<bool>>,
}

/// Checks that the service can apply and observe a real limit here.
#[cfg_attr(
    target_os = "macos",
    expect(
        clippy::unused_async,
        reason = "macOS has no enforceable tree limit to probe"
    )
)]
pub async fn tool_memory_cap_enforceable(spawner: &Spawner) -> bool {
    #[cfg(target_os = "macos")]
    {
        let _ = spawner;
        false
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        match tokio::time::timeout(SETUP_TIMEOUT, platform::probe_memory_cap(spawner)).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::debug!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the system cannot enforce a tool memory cap"
                );
                false
            }
            Err(_) => false,
        }
    }
}

/// Prepares the limit before the authenticated wrapper is released. Fails if the system
/// cannot install the limit or observe its result.
#[cfg_attr(
    target_os = "macos",
    expect(
        clippy::unused_async,
        reason = "macOS has no enforceable tree limit to install"
    )
)]
pub async fn limit_tool_memory(wrapper: PinnedProcess, bytes: u64) -> io::Result<ToolMemoryCap> {
    #[cfg(target_os = "macos")]
    {
        let _ = (wrapper, bytes);
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    tokio::time::timeout(SETUP_TIMEOUT, platform::limit_command(wrapper, bytes))
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
}
