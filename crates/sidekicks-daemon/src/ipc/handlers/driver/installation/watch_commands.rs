//! Background observations live only while the daemon and the place are up.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::place::Place;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::wsl;
use sidekicks_provider::installation::{CheckedBuild, CommandTarget, CommandWatch, read_build};
use sidekicks_provider::wsl::{Request, wait_for_change};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::{Installations, Key};

#[derive(Clone, PartialEq, Eq)]
/// The saved path and its last observed identity.
pub(super) struct Resolution {
    path: Option<String>,
    target: Option<CommandTarget>,
}

impl Installations {
    /// Updates a running watch or starts one for a newly checked place.
    pub(super) fn arm_watch(
        self: &Arc<Self>,
        key: &Key,
        path: Option<String>,
        target: Option<CommandTarget>,
    ) {
        let next = Resolution { path, target };
        let mut watchers = lock(&self.watchers);
        if let Some(sender) = watchers.get(key)
            && !sender.is_closed()
        {
            if *sender.borrow() != next {
                sender.send_replace(next);
            }
            return;
        }
        let (sender, receiver) = watch::channel(next);
        watchers.insert(key.clone(), sender);
        let service = Arc::clone(self);
        let key = key.clone();
        tokio::spawn(async move {
            service
                .stop
                .run_until_cancelled(service.follow(key, receiver))
                .await;
        });
    }

    async fn follow(self: &Arc<Self>, key: Key, mut input: watch::Receiver<Resolution>) {
        let mut retried = false;
        loop {
            let current = input.borrow_and_update().clone();
            tokio::select! {
                changed=input.changed()=>{if changed.is_err(){return;}}
                changed=self.wait_for_command(&key,&current)=>match changed{
                    Err(error) if error.kind()==io::ErrorKind::NotConnected=>return,
                    Err(error)=>{
                        tracing::warn!(%error,provider=%key.0,"the provider command watch failed");
                        // Rearm once. A persistent failure waits for the next command check.
                        if retried{return;}
                        retried=true;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    Ok(())=>{
                        retried=false;
                        let _guard=self.check_lock(&key).lock_owned().await;
                        if input.has_changed().unwrap_or(true){continue;}
                        if let Err(error)=self.recheck_target(&key,&current).await{
                            tracing::warn!(%error,provider=%key.0,"a provider command change could not be checked");
                        }
                    }
                },
            }
        }
    }

    async fn wait_for_command(&self, key: &Key, current: &Resolution) -> io::Result<()> {
        let target = current
            .target
            .as_ref()
            .map(|target| target.resolved_path.clone());
        if let Some(Place::Wsl(place)) = &key.1 {
            return wait_for_change(
                &self.spawner,
                place,
                key.0.clone(),
                current.path.clone(),
                target,
            )
            .await;
        }
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        let environment = self.environment(descriptor);
        let mut watcher = CommandWatch::start(
            descriptor,
            &self.home,
            &environment,
            current.path.clone(),
            target,
        )
        .await?;
        watcher.changed().await
    }

    async fn recheck_target(
        self: &Arc<Self>,
        key: &Key,
        current: &Resolution,
    ) -> Result<(), HandlerError> {
        let internal = |error: io::Error| HandlerError::Internal(Box::new(error));
        let descriptor = self.providers.descriptor(&key.0)?;
        let checked = if let Some(Place::Wsl(place)) = &key.1 {
            let request = Request::Inspect {
                provider: key.0.clone(),
                command: current.path.clone(),
            };
            let Some(checked): Option<Option<CheckedBuild>> =
                wsl::request_if_running(&self.spawner, place, &request)
                    .await
                    .map_err(internal)?
            else {
                return Ok(());
            };
            if checked.as_ref().map(|build| &build.target) == current.target.as_ref() {
                return Ok(());
            }
            Ok(checked)
        } else if let Some(build) = self
            .resolve_native(key, descriptor, current.path.clone())
            .await
            .map_err(internal)?
        {
            let target = CommandTarget::read(build.resolved_executable_path.clone())
                .await
                .map_err(internal)?;
            if Some(&target) == current.target.as_ref() {
                return Ok(());
            }
            let login = Arc::clone(&self.environment.borrow());
            read_build(&self.spawner, build, descriptor, &self.home, &login)
                .await
                .map(Some)
        } else if current.target.is_some() {
            Ok(None)
        } else {
            return Ok(());
        };
        self.commit_check(key, checked, false).await?;
        Ok(())
    }
}
