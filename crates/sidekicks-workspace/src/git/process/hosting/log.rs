//! A log can exceed the Git runner's output limit. Drain its pipe once, keeping a bounded
//! tail and counting every byte before decoding. Only this tail crosses a distribution boundary.

use std::collections::VecDeque;

use sidekicks_contracts::git::hosting::GitCheckLogReadResponse;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::start_child_tree;
use sidekicks_std::child_run::{ChildRunError, end_failed_tree};
use sidekicks_std::output_tail::OUTPUT_CHUNK_BYTES;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

use super::{GitHosting, GitRunner, HostingError, Output, Request, refusal};

const LOG_TAIL_BYTES: usize = 1024 * 1024;

impl GitHosting<'_> {
    /// Runs one authenticated log read on the same machine as the repository.
    pub(super) async fn log_tail(
        &self,
        path: &str,
        run_url: Option<HostingAddress>,
    ) -> Result<GitCheckLogReadResponse, HostingError> {
        let (host, _) = self.address();
        let mut request = Request::new(
            self.kind,
            Some(self.root),
            &["api", "--hostname", host, path],
        );
        request.is_log = true;
        match request.send(self.git, self.place).await? {
            Output::Missing => Err(HostingError::NotAvailable),
            Output::Refused { detail, .. } => Err(HostingError::Host(detail)),
            Output::Success(_) => Err(HostingError::Refused),
            Output::Log { text, total_bytes } => Ok(GitCheckLogReadResponse {
                text,
                truncated: total_bytes > LOG_TAIL_BYTES as u64,
                total_bytes: SafeInt::new(total_bytes).ok_or(HostingError::Refused)?,
                run_url,
            }),
        }
    }
}

/// Streams the log while waiting for the process, with the Git runner’s timeout.
pub(super) async fn read(git: &GitRunner, command: Command) -> Result<Output, HostingError> {
    let pid = std::process::id();
    let mut child = git
        .spawner()
        .run(move || start_child_tree(command, pid))
        .await??;
    let mut stdout = child
        .take_stdout()
        .expect("the hosting command pipes its output");
    let drain = async {
        let mut tail = VecDeque::new();
        let mut total_bytes = 0_u64;
        let mut buffer = vec![0; OUTPUT_CHUNK_BYTES];
        loop {
            let count = stdout.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            total_bytes += count as u64;
            tail.drain(..(tail.len() + count).saturating_sub(LOG_TAIL_BYTES));
            tail.extend(buffer[..count].iter().copied());
        }
        if total_bytes > LOG_TAIL_BYTES as u64 {
            // The byte budget can cut through a multibyte character.
            while tail.front().is_some_and(|byte| byte & 0xc0 == 0x80) {
                tail.pop_front();
            }
        }
        let text = String::from_utf8_lossy(tail.make_contiguous()).into_owned();
        Ok::<_, HostingError>((text, total_bytes))
    };
    let wait = async {
        child
            .wait_with_output(None, git.limits.output_bytes)
            .await
            .map_err(|error| HostingError::Run(ChildRunError::Output(error)))
    };
    let result =
        tokio::time::timeout(git.limits.timeout, async { tokio::try_join!(wait, drain) }).await;
    let (output, (text, total_bytes)) = result
        .unwrap_or_else(|_elapsed| Err(ChildRunError::TimedOut.into()))
        .inspect_err(|_error| end_failed_tree(&git.tree_ends, child))?;
    if output.status.success() {
        Ok(Output::Log { text, total_bytes })
    } else {
        Ok(Output::Refused {
            detail: refusal(&output.stderr),
            response: String::new(),
        })
    }
}
