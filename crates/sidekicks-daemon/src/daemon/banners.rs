//! The login task when another login session owns the service. Follow local attention on the
//! ordinary authenticated connection. The desktop remains the only process that posts banners.

use std::collections::HashSet;
use std::convert::Infallible;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use futures::StreamExt as _;
use sidekicks_client::daemon_connection::handshake_wait::{HandshakeWaitEnd, wait_for_handshake};
use sidekicks_client::daemon_connection::{DaemonEndpoint, HANDSHAKE_DEADLINE};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::attention::{
    AttentionBannerState, AttentionItem, AttentionProjection, AttentionSubscribe,
    AttentionSubscribeRequest, NOTIFY_MOMENT_PREFIX,
};
use sidekicks_platforms::service::{
    ScheduledRegistration, WhileSignedOut, posted_banners, scheduled_service, withdraw_banner,
};
use sidekicks_platforms::{Spawner, restrict_library_search};
use sidekicks_session::attention::banner_launcher::BannerLauncher;
use sidekicks_std::standard_error::write_error_line;

use crate::daemon::start::{ServiceStart, run_service};

/// Runs the login task, falling back to a normal login daemon when the signed-out task can
/// no longer run. A failed connect or subscription lets the scheduler retry the task.
pub(crate) fn run() -> ExitCode {
    match login() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_line(&format!("could not follow the service's banners: {error}"));
            ExitCode::FAILURE
        }
    }
}

fn login() -> io::Result<()> {
    restrict_library_search()?;
    if needs_login_service()? {
        return run_login_service();
    }
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(follow());
    // Both logon triggers can fire together. A password failure may land during the wait.
    if result.is_err() && needs_login_service()? {
        return run_login_service();
    }
    result
}

fn needs_login_service() -> io::Result<bool> {
    let tasks = scheduled_service()
        .filter(|schedule| schedule.registration == ScheduledRegistration::LoginTasks)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no login task"))?;
    let startup = tasks.service.read()?;
    Ok(startup.is_login_enabled
        && matches!(
            startup.while_signed_out,
            WhileSignedOut::Off | WhileSignedOut::PasswordOutOfDate
        ))
}

fn run_login_service() -> io::Result<()> {
    if run_service(&ServiceStart::LoginSession) == ExitCode::SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other("the login service failed"))
    }
}

async fn follow() -> io::Result<()> {
    let connected = wait_for_handshake(
        DaemonEndpoint::this_machine()?,
        HANDSHAKE_DEADLINE,
        |_| {},
        std::future::pending::<Infallible>(),
    )
    .await
    .map_err(io::Error::other)?;
    let connection = match connected {
        HandshakeWaitEnd::Connected(connection) => connection,
        HandshakeWaitEnd::Ended(never) => match never {},
    };
    let (_, mut changes) = connection
        .client()
        .subscribe::<AttentionSubscribe>(&AttentionSubscribeRequest {
            session_id: None,
            scope: None,
            run_id: None,
            banner_poster: None,
        })
        .await
        .map_err(io::Error::other)?;
    let spawner = Spawner::new(tokio::runtime::Handle::current())?;
    let launcher = BannerLauncher::new(Arc::new(spawner));
    let mut previous = Banners {
        raised: tokio::task::spawn_blocking(posted_banners)
            .await
            .map_err(io::Error::other)?
            .unwrap_or_else(|failure| {
                write_error_line(&format!("could not read notification history: {failure}"));
                HashSet::new()
            }),
        pending: HashSet::new(),
    };
    while let Some(next) = changes.next().await {
        let projection = match next {
            Ok(projection) => projection,
            // The task exits with a stopped service. A new service starts its login task again.
            Err(ClientError::Unavailable { .. }) => break,
            Err(error) => return Err(io::Error::other(error)),
        };
        let has_poster = projection.has_banner_poster == Some(true);
        let mut current = Banners::from_projection(projection);
        if !current.pending.is_subset(&previous.pending) {
            launcher.request_start();
        }
        let withdrawn: Vec<_> = previous
            .raised
            .difference(&current.raised)
            .cloned()
            .collect();
        if !has_poster && !withdrawn.is_empty() {
            let failed = tokio::task::spawn_blocking(move || withdraw(withdrawn))
                .await
                .map_err(io::Error::other)?;
            current.raised.extend(failed);
        }
        previous = current;
    }
    connection.close().await;
    Ok(())
}

struct Banners {
    // Moment ids are stable across replacements, entry ids distinguish a new post.
    raised: HashSet<String>,
    pending: HashSet<String>,
}

impl Banners {
    fn from_projection(projection: AttentionProjection) -> Self {
        let mut raised = HashSet::new();
        let mut pending = HashSet::new();
        for item in projection.items {
            let (id, state) = match item {
                AttentionItem::Moment(entry) => {
                    if entry.resolved_at.is_some() {
                        continue;
                    }
                    if matches!(
                        entry.banner_state,
                        Some(AttentionBannerState::Posted | AttentionBannerState::Pending)
                    ) {
                        raised.insert(entry.moment_id.as_str().to_owned());
                    }
                    (entry.id, entry.banner_state)
                }
                AttentionItem::Notify(entry) => (entry.id, entry.banner_state),
                AttentionItem::ProviderBuild(_) => continue,
            };
            if projection.has_banner_poster != Some(true)
                && state == Some(AttentionBannerState::Pending)
            {
                pending.insert(id.as_str().to_owned());
            }
        }
        Self { raised, pending }
    }
}

fn withdraw(moments: Vec<String>) -> Vec<String> {
    moments
        .into_iter()
        .filter(|moment| {
            if moment.starts_with(NOTIFY_MOMENT_PREFIX) {
                return false;
            }
            if let Err(error) = withdraw_banner(moment) {
                write_error_line(&format!("could not remove a banner: {error}"));
                return true;
            }
            false
        })
        .collect()
}
