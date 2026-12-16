//! The wrapper channel of a session on the relay's executor.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::command::channel::CommandChannel;
use sidekicks_provider::command::channel::endpoint::{CommandEndpoint, CommandWatch};
use sidekicks_provider::command::channel::follower::CommandChannelFollower;
use sidekicks_provider::command::channel::records::LineCapture;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_std::mutex_lock::lock;
use std::sync::Arc;

use super::executor::{CodexExecutor, ExecutorProcess};
use super::{
    CodexExecRelay, RELAY_CHANNEL_FOLDER, SessionChannel, compose_codex_command_channel_folder,
};

impl CodexExecRelay {
    /// `session_id`'s channel for its relayed commands, opened and followed at its first command,
    /// once for the session however many commands start at once; `None` while the running
    /// commands are not registered or no executor runs.
    pub(super) async fn session_channel(
        &self,
        session_id: SessionId,
        executor: &CodexExecutor,
    ) -> std::io::Result<Option<Arc<SessionChannel>>> {
        let (Some(sets), Some(process)) = (
            self.dependencies.command_output.port().cloned(),
            executor.process().cloned(),
        ) else {
            return Ok(None);
        };
        let cell = Arc::clone(lock(&self.channels).entry(session_id).or_default());
        let channel = Arc::clone(
            cell.get_or_try_init(|| self.open_session_channel(session_id, sets, process))
                .await?,
        );
        // Read once the cell holds the channel: a session forgotten before then keeps none, so
        // nothing else would close it.
        let is_kept = lock(&self.channels)
            .get(&session_id)
            .is_some_and(|kept| Arc::ptr_eq(kept, &cell));
        if is_kept {
            return Ok(Some(channel));
        }
        self.close_session_channel(session_id, &channel).await?;
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the session closed while its command channel opened",
        ))
    }

    // Opens `session_id`'s channel for the pinned executor and follows its records into
    // `sets`; a channel that cannot be followed takes its folder with it.
    async fn open_session_channel(
        &self,
        session_id: SessionId,
        sets: Arc<RunningCommandSets>,
        process: ExecutorProcess,
    ) -> std::io::Result<Arc<SessionChannel>> {
        let (channel, watch) = if let ExecutorProcess::Guest(place, key) = process {
            let (channel, watch) = CommandEndpoint::open_guest(
                &self.dependencies.spawner,
                &place,
                session_id,
                RELAY_CHANNEL_FOLDER,
            )
            .await?;
            channel.bind_guest(key).await?;
            (channel, watch)
        } else {
            let folder = compose_codex_command_channel_folder(
                &self.dependencies.command_channel_root,
                session_id,
            );
            let caller_processes = Arc::clone(&self.dependencies.caller_processes);
            let wrapper = self.dependencies.wrapper_program.clone();
            let askpass = self.dependencies.askpass_program.clone();
            let channel = tokio::task::spawn_blocking(move || {
                CommandChannel::open(folder, caller_processes, &wrapper, &askpass)
            })
            .await
            .map_err(std::io::Error::other)??;
            let watch = channel.watch().await?;
            if let ExecutorProcess::Local(pin) = process {
                channel.bind(pin);
            }
            (
                CommandEndpoint::from(Arc::new(channel)),
                CommandWatch::from(watch),
            )
        };
        match self.follow_session_channel(session_id, &channel, sets, watch) {
            Ok(followed) => Ok(followed),
            Err(error) => {
                if let Err(close_error) = channel.close().await {
                    tracing::warn!(
                        %session_id,
                        error = &close_error as &(dyn std::error::Error + 'static),
                        "a command channel that could not be followed left its folder behind"
                    );
                }
                Err(error)
            }
        }
    }

    // The opened `channel` bound to the pinned executor and followed into `sets`.
    fn follow_session_channel(
        &self,
        session_id: SessionId,
        channel: &CommandEndpoint,
        sets: Arc<RunningCommandSets>,
        watch: CommandWatch,
    ) -> std::io::Result<Arc<SessionChannel>> {
        let environment = channel
            .environment()
            .into_iter()
            .map(|(name, value)| {
                value
                    .into_string()
                    .map(|value| (name.to_owned(), value))
                    .map_err(|value| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("the path {} is no text", value.to_string_lossy()),
                        )
                    })
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        // The relay's channel serves the session's own service, never a run's process apart.
        let followed = sidekicks_provider::command::channel::records::follow_channel_records(
            session_id,
            None,
            channel.clone(),
            watch,
            sets,
            Arc::clone(&self.dependencies.input_waits),
            LineCapture {
                capture: Arc::clone(&self.dependencies.command_capture),
                noted_calls: None,
            },
        );
        let follower = tokio::spawn(async move {
            // The watch failing ends the following; the rows keep what Codex reports of them.
            if let Err(error) = followed.await {
                tracing::error!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a Codex session's relayed command channel stopped being followed"
                );
            }
        });
        Ok(Arc::new(SessionChannel {
            channel: channel.clone(),
            environment,
            follower: CommandChannelFollower::new(channel.clone(), Some(follower)),
        }))
    }
}
