//! The answer's continue: what a resume carries to continue a lead the daemon's restart held on
//! the person, once every answer it waited on, its own or a helper's beneath it, was given, and
//! the one text each driver sends the lead for it.

use jiff::Timestamp;
use sidekicks_contracts::approval::{ApprovalDecision, ApprovalRequestId};
use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;

use crate::driver::idle_sleep::KeptSchedule;

/// A held lead's continue: the lead, what was asked and answered while no process held the
/// session, and the timed fires that came due meanwhile and never ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRunContinue {
    /// The lead run the continue goes to.
    pub lead_run_id: RunId,
    /// What the lead and the helpers beneath it were answered, oldest first; never empty.
    pub entries: Vec<ContinueEntry>,
    /// The session's timed fires whose time passed while the lead was held.
    pub missed_fires: Vec<MissedFire>,
}

/// A timed fire whose time passed while its lead was held, so it never ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissedFire {
    /// When it was due.
    pub due_at: Timestamp,
    /// The schedule of the recurring job it was a run of; `None` for a single fire.
    pub cron: Option<String>,
}

/// One answer a held lead's continue carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContinueEntry {
    /// The run that asked: the lead, or a helper beneath it.
    pub run_id: RunId,
    /// The provider's own id of the helper that asked; `None` for the lead.
    pub subagent_id: Option<SubagentId>,
    /// What was asked and what the person answered.
    pub answer: ContinueAnswer,
}

/// What a held run was asked and answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContinueAnswer {
    /// A card the run raised and the person's answer to it.
    Approval {
        /// The card.
        approval_request_id: ApprovalRequestId,
        /// The words the card named, such as the command.
        subject: String,
        /// The tool the card held a call of, where it named one.
        tool_name: Option<String>,
        /// The person's answer.
        decision: ApprovalDecision,
        /// The `why not` words of a decline that carried any.
        decline_reason: Option<String>,
        /// The command or path as the person corrected it, on an approval that corrected one.
        edited_action: Option<String>,
    },
    /// A question the run asked and the person's answer, a secret read only as answered.
    Question {
        /// The question.
        question_id: QuestionId,
        /// The question's pages, one line each.
        question: String,
        /// The answers, one line each.
        answer: String,
    },
    /// A paused run the person continued, the lead or a helper, with the words that waited for
    /// it.
    Continued {
        /// The waiting messages' words, each file a line naming its path; `None` with none.
        words: Option<String>,
    },
}

impl HeldRunContinue {
    /// The continue of `lead_run_id` with `entries`, naming each of the session's
    /// `kept_schedules` whose fire, as the provider stated it, is already past at `now` while the
    /// daemon still counted it; a recurring job the provider named no time for has no run known to
    /// have come due, and one due at or past its expiry is not counted, since a resume after its
    /// expiry no longer restores the job.
    pub fn new(
        lead_run_id: RunId,
        entries: Vec<ContinueEntry>,
        kept_schedules: &[KeptSchedule],
        now: Timestamp,
    ) -> Self {
        let missed_fires = kept_schedules
            .iter()
            .filter_map(|schedule| {
                let due_at = schedule
                    .stated_fire_at()
                    .filter(|fire| *fire <= now && schedule.is_kept_at(*fire))?;
                let cron = match schedule {
                    KeptSchedule::Once { .. } => None,
                    KeptSchedule::Recurring { cron, .. } => Some(cron.clone()),
                };
                Some(MissedFire { due_at, cron })
            })
            .collect();
        Self {
            lead_run_id,
            entries,
            missed_fires,
        }
    }
}

/// The text a driver sends the held lead to continue it: one line naming what was asked and the
/// answer for each entry, a helper's entry closed by `ask_helper_again`, the driver's own sentence
/// asking the lead to continue that helper, and one line for each timed fire that never ran.
pub fn compose_continuation_text(
    held_run_continue: &HeldRunContinue,
    ask_helper_again: impl Fn(&SubagentId) -> String,
) -> String {
    let mut lines =
        vec!["While the app restarted, the person answered what you were waiting on:".to_owned()];
    for entry in &held_run_continue.entries {
        let asker = entry.subagent_id.as_ref().map_or_else(
            || "You".to_owned(),
            |subagent_id| format!("Your helper {}", subagent_id.as_str()),
        );
        let mut line = match &entry.answer {
            ContinueAnswer::Approval {
                subject,
                tool_name,
                decision,
                decline_reason,
                edited_action,
                ..
            } => {
                let asked = tool_name.as_ref().map_or_else(
                    || one_line(subject),
                    |tool_name| format!("{tool_name}: {}", one_line(subject)),
                );
                let answered = match decision {
                    ApprovalDecision::Approved => edited_action.as_ref().map_or_else(
                        || "approved it".to_owned(),
                        |edited| format!("approved it, changed to: {}", one_line(edited)),
                    ),
                    ApprovalDecision::Rejected => decline_reason.as_ref().map_or_else(
                        || "declined it".to_owned(),
                        |reason| format!("declined it: {}", one_line(reason)),
                    ),
                };
                format!(
                    "{asker} asked to approve {} The person {}",
                    sentence(&asked),
                    sentence(&answered)
                )
            }
            ContinueAnswer::Question {
                question, answer, ..
            } => format!(
                "{asker} asked: {} The person answered: {}",
                sentence(question),
                sentence(answer)
            ),
            ContinueAnswer::Continued { words } => {
                let (paused, continued) = if entry.subagent_id.is_none() {
                    ("You were paused".to_owned(), "you")
                } else {
                    (format!("{asker} was paused"), "it")
                };
                words.as_ref().map_or_else(
                    || format!("{paused}, and the person continued {continued}."),
                    |words| {
                        format!(
                            "{paused}, and the person continued {continued} with: {}",
                            sentence(words)
                        )
                    },
                )
            }
        };
        if let Some(subagent_id) = &entry.subagent_id {
            line.push(' ');
            line.push_str(&ask_helper_again(subagent_id));
        }
        lines.push(line);
    }
    for MissedFire { due_at, cron } in &held_run_continue.missed_fires {
        lines.push(cron.as_ref().map_or_else(
            || format!("A scheduled run due at {due_at} did not run while you waited."),
            |cron| {
                format!(
                    "A run of the schedule {cron} due at {due_at} did not run while you waited."
                )
            },
        ));
    }
    lines.join("\n")
}

// `text` on one line, its lines joined with "; ".
fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

// `text` on one line closed as a sentence: a period added unless it already ends in one, a
// question mark or an exclamation mark.
fn sentence(text: &str) -> String {
    let mut sentence = one_line(text);
    if !sentence.ends_with(['.', '?', '!']) {
        sentence.push('.');
    }
    sentence
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};
    use sidekicks_contracts::run::subagent::SubagentId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;

    use super::{
        ApprovalRequestId, ContinueAnswer, ContinueEntry, HeldRunContinue, QuestionId,
        compose_continuation_text,
    };
    use crate::driver::idle_sleep::KeptSchedule;
    use crate::driver::test_registry::new_run_id;

    // The text names each answer and each fire whose stated time passed, and no fire still ahead,
    // with no stated time, or due at or past its job's expiry; words that end a sentence take no
    // second period. Killed by the past test flipped (the future fire named, the past ones not),
    // by a fire with no stated time counted missed, by the expiry not read (the expired job's fire
    // named), by the period added always (`Which branch?.`), and by the lead's continue worded
    // as a helper's (`You was paused`).
    #[test]
    fn the_text_names_the_answers_and_only_the_fires_already_past() {
        let now = Timestamp::from_second(1_800_000_000).expect("a time in range");
        let (past, ahead) = (
            now - SignedDuration::from_hours(1),
            now + SignedDuration::from_hours(1),
        );
        let lead = new_run_id();
        let helper = SubagentId::new("helper-1".to_owned()).expect("a helper id fits");
        let entries = vec![
            ContinueEntry {
                run_id: lead,
                subagent_id: None,
                answer: ContinueAnswer::Question {
                    question_id: QuestionId::try_from(mint_uuid_v7())
                        .expect("a minted UUID is a question's id"),
                    question: "Which branch?".to_owned(),
                    answer: "main".to_owned(),
                },
            },
            ContinueEntry {
                run_id: new_run_id(),
                subagent_id: Some(helper),
                answer: ContinueAnswer::Approval {
                    approval_request_id: ApprovalRequestId::try_from(mint_uuid_v7())
                        .expect("a minted UUID is an ask's id"),
                    subject: "rm -rf build".to_owned(),
                    tool_name: Some("Bash".to_owned()),
                    decision: sidekicks_contracts::approval::ApprovalDecision::Rejected,
                    decline_reason: Some("keep it".to_owned()),
                    edited_action: None,
                },
            },
            ContinueEntry {
                run_id: lead,
                subagent_id: None,
                answer: ContinueAnswer::Continued {
                    words: Some("check the logs".to_owned()),
                },
            },
        ];
        let schedules = [
            KeptSchedule::Once {
                fires_at: past,
                job_id: None,
            },
            KeptSchedule::Once {
                fires_at: ahead,
                job_id: None,
            },
            KeptSchedule::Recurring {
                cron: "0 9 * * *".to_owned(),
                next_fire_at: Some(past),
                expires_at: Some(ahead),
                job_id: None,
            },
            KeptSchedule::Recurring {
                cron: "*/5 * * * *".to_owned(),
                next_fire_at: None,
                expires_at: Some(ahead),
                job_id: None,
            },
            KeptSchedule::Recurring {
                cron: "30 8 * * *".to_owned(),
                next_fire_at: Some(past),
                expires_at: Some(past),
                job_id: None,
            },
        ];

        let held_run_continue = HeldRunContinue::new(lead, entries, &schedules, now);
        let text = compose_continuation_text(&held_run_continue, |subagent_id| {
            format!("Message {}.", subagent_id.as_str())
        });

        assert_eq!(
            text,
            format!(
                "While the app restarted, the person answered what you were waiting on:\n\
                 You asked: Which branch? The person answered: main.\n\
                 Your helper helper-1 asked to approve Bash: rm -rf build. The person declined \
                 it: keep it. Message helper-1.\n\
                 You were paused, and the person continued you with: check the logs.\n\
                 A scheduled run due at {past} did not run while you waited.\n\
                 A run of the schedule 0 9 * * * due at {past} did not run while you waited."
            )
        );
    }
}
