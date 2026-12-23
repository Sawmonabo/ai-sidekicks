//! The same plain-text message goes to both outgoing mail transports.

use std::fmt::Write as _;

use jiff::{Timestamp, tz::TimeZone};
use sidekicks_contracts::app_link::{AppLinkTarget, compose_app_link};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::HourField;

/// Plain text for SMTP or Microsoft Graph.
pub(super) struct MailMessage {
    pub(super) subject: String,
    pub(super) body: String,
}

/// One named moment with no conversation content.
pub(super) struct DigestLine {
    pub(super) kind: Kind,
    pub(super) name: NonEmptyText,
    pub(super) at: Timestamp,
    pub(super) target: AppLinkTarget,
}

/// Ordering and subject groups in a digest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Waiting,
    Finished,
    Failed,
    Notify,
}

impl MailMessage {
    /// The test contains no activity or links.
    pub(super) fn test() -> Self {
        Self {
            subject: "Sidekicks test email".to_owned(),
            body: "This address can receive your email digest.".to_owned(),
        }
    }

    /// Group the selected moments and show their times on the computer’s own clock.
    pub(super) fn compose(
        lines: &[DigestLine],
        now: Timestamp,
        zone: &TimeZone,
        hour: HourField,
    ) -> Self {
        let today = now.to_zoned(zone.clone()).date();
        let mut counts = Vec::new();
        let mut body = String::new();
        for kind in [Kind::Waiting, Kind::Finished, Kind::Failed, Kind::Notify] {
            let mut count = 0;
            for line in lines.iter().filter(|line| line.kind == kind) {
                count += 1;
                let local = line.at.to_zoned(zone.clone());
                let time = hour.time_of_day(local.hour(), local.minute());
                let date = if local.date() < today {
                    local.strftime("%b %-d, ").to_string()
                } else {
                    String::new()
                };
                let name = line.name.as_str().replace(['\r', '\n'], " ");
                writeln!(
                    body,
                    "{name} · {date}{time} · {}",
                    compose_app_link(&line.target)
                )
                .expect("writing to text always succeeds");
            }
            if count > 0 {
                let word = match kind {
                    Kind::Waiting => "waiting on you",
                    Kind::Finished => "finished",
                    Kind::Failed => "failed",
                    Kind::Notify if count == 1 => "notify step",
                    Kind::Notify => "notify steps",
                };
                counts.push(format!("{count} {word}"));
            }
        }
        Self {
            subject: counts.join(" · "),
            body,
        }
    }
}
