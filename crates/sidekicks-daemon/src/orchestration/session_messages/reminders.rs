//! One wall-clock timer covers reminders across sessions, including overdue notes on restart.

use std::sync::Arc;
use std::time::SystemTime;

use futures::future::BoxFuture;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::session_messages::SessionMessageKind;
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_std::scheduler::armed_instant::{ArmedInstant, InstantJob};

use super::SessionMessageService;

impl SessionMessageService {
    /// Persist before rearming, so an interruption between the two loses no reminder.
    pub(crate) async fn remind(
        self: &Arc<Self>,
        session: SessionId,
        note: FreeFormText<{ usize::MAX }>,
        due: Timestamp,
    ) -> Result<(), SessionMessagingError> {
        self.reminders.set(&session, note, due).await?;
        self.arm_reminders().await;
        Ok(())
    }

    pub(super) async fn arm_reminders(self: &Arc<Self>) {
        let _arming = self.arming.lock().await;
        match self.reminders.earliest_due().await {
            Ok(next) => ArmedInstant::arm(
                self,
                next.map(|due| {
                    SystemTime::from(due.timestamp().expect("a stored reminder has a time"))
                }),
            ),
            Err(error) => ArmedInstant::retry_while_empty(self, &error),
        }
    }
}

impl InstantJob for SessionMessageService {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.alarm
    }

    fn fire(
        self: Arc<Self>,
        instant: SystemTime,
    ) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
        Box::pin(async move {
            let mut failure = None;
            // Freeze the cutoff for this pass. A failed delivery stays for retry without
            // preventing other overdue notes, even those with the very same deadline.
            let through = Timestamp::try_from(instant)?.max(Timestamp::now());
            let mut after = None;
            loop {
                let page = self.reminders.due_by(through, after).await?;
                if page.is_empty() {
                    break;
                }
                for key in &page {
                    if self.stop.is_cancelled() {
                        return Ok(());
                    }
                    let Some(due) = self.reminders.read(key.id).await? else {
                        continue;
                    };
                    let when = |time: &sidekicks_contracts::wire::instant::WireInstant| {
                        time.timestamp()
                            .expect("a stored reminder has a time")
                            .to_zoned(TimeZone::system())
                    };
                    let message = SessionMessageKind::Reminder {
                        set_at: when(&due.set_at),
                        due_at: when(&due.due_at),
                        note: due.note.into_string(),
                    };
                    match self
                        .arrive(
                            due.session_id,
                            false,
                            sidekicks_session::messaging::paused_queue::MessageSource::Hosted(
                                due.session_id,
                            ),
                            "Reminder".into(),
                            message,
                            due.id.message_id(),
                        )
                        .await
                    {
                        Ok(()) => {
                            self.reminders.remove(due.id).await?;
                        }
                        Err(error) => {
                            failure = Some(error);
                        }
                    }
                }
                after = page.into_iter().next_back();
            }
            if let Some(error) = failure {
                return Err(error.into());
            }
            self.arm_reminders().await;
            Ok(())
        })
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            self.arm_reminders().await;
        })
    }
}
