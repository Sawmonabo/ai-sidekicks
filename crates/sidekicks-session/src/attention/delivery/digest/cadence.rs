//! One wall-clock job wakes a separate sender. The sender always checks the current settings,
//! eligibility and durable attempt time before sending, including after a restart or clock jump.

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::{Timestamp, tz::TimeZone};
use sidekicks_contracts::attention::AttentionMailSignIn;
use sidekicks_contracts::machine::settings::{
    EmailDigestPeriod, EmailDigestSettings, MachineSettings,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::{system_hour_field, wait_for_network_address};
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::armed_instant::{ArmedInstant, InstantJob};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use super::mail_server::{MailServer, resolve};
use super::{DigestError, EmailDigest, MailMessage, MailResult, Stamp, deadline, lines, wire_time};

#[derive(Default)]
struct Schedule {
    delivery: Option<Timestamp>,
    refresh: Option<Timestamp>,
    // A keychain recheck wakes the scheduler without authorizing a refresh or a send.
    account_recheck: Option<Timestamp>,
    // Only watch new entries while there is no earlier candidate.
    watch_entries: bool,
}

impl EmailDigest {
    /// Own the digest timer and any active delivery until the daemon stops.
    pub(super) async fn run(
        self: Arc<Self>,
        mut settings: watch::Receiver<MachineSettings>,
        stop: CancellationToken,
    ) {
        let mut attention = self.changes.follow(None);
        let mut wakes = self.scheduler.on_wake();
        let mut after_wake = false;
        let mut hear_wakes = true;
        let mut empty_until = None;
        let mut refresh_retry = None;
        let failures = FailureEpisode::default();
        while !stop.is_cancelled() && settings.has_changed().is_ok() {
            attention.borrow_and_update();
            let current = settings
                .borrow_and_update()
                .notifications
                .email_digest
                .clone();
            let mut watch_entries = false;
            match self.schedule(&current, empty_until, refresh_retry).await {
                Ok(schedule) => {
                    watch_entries = schedule.watch_entries;
                    let next = schedule.delivery.into_iter().chain(schedule.refresh).min();
                    if let Some(due) = next
                        && due <= self.now()
                    {
                        let period = period(current.after);
                        if after_wake {
                            let remaining = deadline(due, period).duration_since(self.now());
                            let bound = Duration::try_from(remaining).unwrap_or_default();
                            tokio::select! {
                                () = stop.cancelled() => break,
                                changed = settings.changed() => {
                                    if changed.is_err() { break; }
                                    continue;
                                }
                                () = self.changed.notified() => continue,
                                result = tokio::time::timeout(bound, wait_for_network_address()) => {
                                    if let Ok(Err(error)) = result {
                                        tracing::warn!(error = &error as &dyn Error,
                                            "could not watch network addresses after wake");
                                    }
                                }
                            }
                            after_wake = false;
                        }
                        let refresh_only = schedule.delivery.is_none_or(|send| send > self.now());
                        let result = self
                            .fire_due(&current, refresh_only, &mut settings, &stop)
                            .await;
                        match result {
                            Ok(Fire::SettingsChanged) => {
                                // A file edit may precede the settings watch. Do not send for the
                                // old mailbox or repeatedly schedule it while its view is stale.
                                ArmedInstant::arm(&self, None);
                                tokio::select! {
                                    () = stop.cancelled() => break,
                                    () = self.changed.notified() => {}
                                    changed = settings.changed() => {
                                        if changed.is_err() { break; }
                                    }
                                }
                                empty_until = None;
                                refresh_retry = None;
                            }
                            Ok(Fire::Empty) => {
                                empty_until = Some(deadline(self.now(), period));
                            }
                            Ok(Fire::RefreshFailed) => {
                                refresh_retry = Some(deadline(self.now(), period));
                            }
                            Ok(Fire::Settled) => {
                                empty_until = None;
                                // A failed token write-back must not cause a rapid second
                                // refresh after the normal delivery already tried to renew it.
                                refresh_retry =
                                    schedule.refresh.map(|_| deadline(self.now(), period));
                            }
                            Err(error) => {
                                self.retry(&failures, &error);
                                tokio::select! {
                                    () = stop.cancelled() => break,
                                    () = self.changed.notified() => {}
                                    changed = settings.changed() => {
                                        if changed.is_err() { break; }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    after_wake = false;
                    failures.mark_succeeded();
                    let wake = next.into_iter().chain(schedule.account_recheck).min();
                    ArmedInstant::arm(&self, wake.map(SystemTime::from));
                }
                Err(error) => self.retry(&failures, &error),
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                wake = wakes.recv(), if hear_wakes => match wake {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => after_wake = true,
                    Err(broadcast::error::RecvError::Closed) => hear_wakes = false,
                },
                changed = settings.changed() => {
                    if changed.is_err() { break; }
                    if current != settings.borrow().notifications.email_digest {
                        empty_until = None;
                        refresh_retry = None;
                    }
                }
                changed = attention.changed(), if watch_entries => {
                    if changed.is_err() { break; }
                }
                () = self.changed.notified() => {}
            }
        }
        self.microsoft.stop().await;
        ArmedInstant::arm(&self, None);
    }

    fn retry(self: &Arc<Self>, failures: &FailureEpisode, error: &DigestError) {
        if failures.is_first_failure() {
            tracing::warn!(
                error = error as &(dyn Error + 'static),
                "could not run the email digest"
            );
        }
        ArmedInstant::schedule_retry_after_failure(self);
    }

    async fn schedule(
        &self,
        settings: &EmailDigestSettings,
        empty_until: Option<Timestamp>,
        refresh_retry: Option<Timestamp>,
    ) -> Result<Schedule, DigestError> {
        if settings.send_to.is_none() {
            return Ok(Schedule::default());
        }
        let Ok(server) = resolve(settings) else {
            return Ok(Schedule::default());
        };
        let mut schedule = Schedule::default();
        let ready = if server.is_microsoft() {
            match self.account_status(Some(server.send_to)).await {
                Ok((sign_in, refresh)) => {
                    schedule.refresh = refresh.map(|at| at.max(refresh_retry.unwrap_or(at)));
                    sign_in == AttentionMailSignIn::SignedIn
                }
                Err(error) => {
                    // A locked store hides the idle refresh time. Recheck in one period even
                    // without new entries, but still count any earlier delivery that's due.
                    tracing::debug!(
                        cause = ?error.cause(),
                        "the mail sign-in could not be read, scheduling a keychain recheck"
                    );
                    schedule.account_recheck = Some(deadline(self.now(), period(settings.after)));
                    true
                }
            }
        } else {
            settings.enabled && self.has_password(&server).await.unwrap_or(true)
        };
        if !(settings.enabled && ready) {
            return Ok(schedule);
        }
        let first = self
            .pool
            .read(ReadLength::Short, |reader| {
                Ok::<_, DigestError>(lines::earliest(reader)?)
            })
            .await?;
        if let Some(first) = first {
            let last = self
                .outcome()
                .await?
                .last_outcome
                .and_then(|outcome| outcome.at.timestamp());
            let next = deadline(first.max(last.unwrap_or(first)), period(settings.after));
            schedule.delivery = Some(next.max(empty_until.unwrap_or(next)));
        } else {
            schedule.watch_entries = true;
        }
        Ok(schedule)
    }

    async fn fire_due(
        &self,
        expected: &EmailDigestSettings,
        refresh_only: bool,
        settings: &mut watch::Receiver<MachineSettings>,
        stop: &CancellationToken,
    ) -> Result<Fire, DigestError> {
        let current = self.settings().await?;
        if &current != expected {
            return Ok(Fire::SettingsChanged);
        }
        let Ok(server) = resolve(&current) else {
            return Ok(Fire::Settled);
        };
        let now = self.now();
        let (message, entries) = if refresh_only {
            (None, Vec::new())
        } else {
            // A cutoff before the first wire instant cannot include an entry.
            let Some(through) = now
                .checked_sub(period(current.after))
                .ok()
                .and_then(WireInstant::from_timestamp)
            else {
                return Ok(Fire::Empty);
            };
            let batch = self
                .pool
                .read(ReadLength::Long, move |reader| lines::due(reader, &through))
                .await?;
            if batch.lines.is_empty() {
                return Ok(Fire::Empty);
            }
            let message = tokio::task::spawn_blocking(move || {
                Ok::<_, DigestError>(MailMessage::compose(
                    &batch.lines,
                    now,
                    &TimeZone::system(),
                    system_hour_field()?,
                ))
            })
            .await??;
            (Some(message), batch.entries)
        };
        self.attempt(
            &server,
            message.as_ref(),
            &entries,
            settings,
            &current,
            stop,
        )
        .await
    }

    async fn attempt(
        &self,
        server: &MailServer<'_>,
        message: Option<&MailMessage>,
        entries: &[String],
        settings: &mut watch::Receiver<MachineSettings>,
        current: &EmailDigestSettings,
        stop: &CancellationToken,
    ) -> Result<Fire, DigestError> {
        let held = self.secrets.lock().await;
        let _attempt = self.attempt.lock().await;
        let cancel = stop.child_token();
        *lock(&self.cancel) = cancel.clone();
        let at = wire_time(self.now());
        let mut stamp = Stamp::new(Arc::clone(&self.writer), entries, at.clone());
        let sent = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            _changed = settings.wait_for(|next| &next.notifications.email_digest != current) => None,
            result = async {
                if let Some(message) = message {
                    self.send(server, message, &mut stamp, held).await
                } else {
                    self.send_graph(server.send_to, None, &mut stamp).await
                }
            } => Some(result),
        };
        stamp.settle().await?;
        let Some(sent) = sent else {
            return Ok(Fire::Settled);
        };
        let result = match sent {
            Ok(result) => result,
            Err(DigestError::Store(refusal)) => {
                MailResult::StoreUnavailable(refusal.cause().into())
            }
            Err(error @ DigestError::Write(_)) if message.is_some() => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "could not stamp the digest before sending"
                );
                MailResult::Unreachable
            }
            Err(error) => return Err(error),
        };
        if message.is_some() {
            self.record(at, result).await?;
        } else if result != MailResult::Delivered {
            return Ok(Fire::RefreshFailed);
        }
        Ok(Fire::Settled)
    }
}

impl InstantJob for EmailDigest {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.timer
    }

    fn fire(
        self: Arc<Self>,
        _instant: SystemTime,
    ) -> BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>> {
        self.changed.notify_one();
        async { Ok(()) }.boxed()
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        self.changed.notify_one();
        async {}.boxed()
    }
}

enum Fire {
    SettingsChanged,
    Empty,
    Settled,
    RefreshFailed,
}

fn period(period: EmailDigestPeriod) -> Duration {
    Duration::from_hours(match period {
        EmailDigestPeriod::Hour => 1,
        EmailDigestPeriod::FourHours => 4,
        EmailDigestPeriod::Day => 24,
    })
}
