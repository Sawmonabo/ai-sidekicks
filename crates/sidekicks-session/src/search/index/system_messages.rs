//! The words of persisted system messages. Only fields shown in the conversation are
//! searchable. A payload, event name, identifier or hidden diagnostic is never indexed whole.

use serde_json::Value;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::restore::SessionRestoreSkipReason;
use sidekicks_contracts::transcript::search as words;
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_std::number::LocalNumberFormat;

/// The search text of one system message, absent for rows the conversation does not draw.
pub(super) fn message_text(
    kind: SessionEventType,
    event: &Value,
    lead: Option<&str>,
    find_descriptor: Option<&ProviderDescriptorLookup>,
    numbers: &LocalNumberFormat,
    live_children: Option<u64>,
) -> Option<String> {
    let descriptor = event["provider"]
        .as_str()
        .and_then(|id| find_descriptor?(id));
    let provider = descriptor
        .map(|description| description.name)
        .or_else(|| event["provider"].as_str());
    let settings = descriptor.map_or("settings", |description| description.settings_file_word);
    let for_lead = lead.is_some() && event["agentId"].as_str() == lead;
    let text = |key: &str| event[key].as_str();
    Some(match kind {
        SessionEventType::SessionCreated => format!(
            "{} {}",
            words::FORKED_FROM_LABEL,
            event["parent"]["title"].as_str()?
        ),
        SessionEventType::SessionContextCompacted => {
            with_detail(words::COMPACTION_LABEL, text("summary"))
        }
        SessionEventType::SessionRestoreCompleted => restore(event, numbers)?,
        SessionEventType::AgentRunStepLimitReached
        | SessionEventType::SessionSpendLimitReached
        | SessionEventType::SessionExchangeEnded
        | SessionEventType::AgentTurnInterrupted
        | SessionEventType::AgentChildrenStopped
        | SessionEventType::AgentRunTokenLimitReached => {
            interruption(kind, event, numbers, live_children)?
        }
        SessionEventType::SessionNoticePosted => notice(event, for_lead, provider, settings)?,
        SessionEventType::GitSettled => git(event)?,
        SessionEventType::SessionSideQuestionAnswered => format!(
            "{}\n{}\n{}",
            words::SIDE_QUESTION_LABEL,
            text("question")?,
            text("answer")?
        ),
        SessionEventType::SessionGoalUpdated
        | SessionEventType::SessionGoalCleared
        | SessionEventType::ApprovalReviewerFlagged
        | SessionEventType::AgentTurnRerouted => agent_message(kind, event, for_lead)?,
        SessionEventType::AgentRunRecoveryStepsAdded => {
            let count = event["count"].as_u64()?;
            if let Some(terminal) = event.get("terminal") {
                let turn = if count == 1 { "turn" } else { "turns" };
                let label = format!("Added {} {turn} from the terminal", numbers.count(count));
                let counts = [
                    ("input", "input"),
                    ("output", "output"),
                    ("cacheRead", "cache read"),
                    ("cacheWrite", "cache write"),
                ]
                .into_iter()
                .filter_map(|(field, axis)| {
                    let value = terminal.get(field)?.as_u64()?;
                    let token = if value == 1 { "token" } else { "tokens" };
                    Some(format!("{} {axis} {token}", numbers.count(value)))
                })
                .collect::<Vec<_>>();
                with_detail(
                    &label,
                    (!counts.is_empty()).then(|| counts.join(" · ")).as_deref(),
                )
            } else {
                let step = if count == 1 { "step" } else { "steps" };
                format!(
                    "Added {} {step} from {}'s record after the restart",
                    numbers.count(count),
                    provider?
                )
            }
        }
        SessionEventType::AgentRunFailed => {
            let Some(exit) = event.get("processExit") else {
                let cause = &event["failureCause"];
                let code = cause["code"].as_str()?;
                if cause["cause"] == "setupFailed"
                    && (code == RefusalCode::ProviderUnavailable.as_str()
                        || code == RefusalCode::GitActionUnavailable.as_str())
                {
                    return cause["message"].as_str().map(str::to_owned);
                }
                return None;
            };
            with_detail(
                &format!(
                    "{}\n{}",
                    words::TURN_ENDED_LABEL,
                    process_end(provider?, exit)
                ),
                exit["outputTail"].as_str(),
            )
        }
        SessionEventType::SessionConverted => {
            let copied = event["copiedCount"].as_u64()?;
            let skipped = event["skippedCount"].as_u64()?;
            let unit = if copied == 1 { "file" } else { "files" };
            let mut label = format!(
                "{} · {} {unit} copied",
                words::CONVERTED_TO_PROJECT_LABEL,
                numbers.count(copied)
            );
            if skipped > 0 {
                label.push_str(&format!(" · {} not copied", numbers.count(skipped)));
            }
            if let Some(note) = text("note") {
                label.push_str(&format!("\n{}\n{note}", words::CONVERSION_NOTE_LABEL));
            }
            label
        }
        SessionEventType::WorktreeBound => format!(
            "{} {} {} {}",
            words::WORKTREE_LABEL,
            text("name")?,
            words::CREATED_OFF_LABEL,
            text("baseRef")?
        ),
        SessionEventType::WorkspacePrepared => match event["movedTo"]["kind"].as_str()? {
            "worktree" => format!(
                "{} {}",
                words::MOVED_TO_WORKTREE_LABEL,
                event["movedTo"]["name"].as_str()?
            ),
            "repoRoot" => words::MOVED_TO_REPO_ROOT_LABEL.into(),
            _ => return None,
        },
        SessionEventType::WorktreeRetired => format!(
            "{} {} {}",
            words::WORKTREE_LABEL,
            text("name")?,
            words::REMOVED_LABEL
        ),
        SessionEventType::SessionSweptToCheckout => words::SWEPT_TO_CHECKOUT_LABEL.into(),
        _ => return None,
    })
}

fn interruption(
    kind: SessionEventType,
    event: &Value,
    numbers: &LocalNumberFormat,
    live_children: Option<u64>,
) -> Option<String> {
    let label = || {
        let mut label = words::TURN_INTERRUPTED_LABEL.to_owned();
        if let Some(live) = live_children {
            let suffix = if live == 1 {
                words::RUNNING_CHILD_LABEL
            } else {
                words::RUNNING_CHILDREN_LABEL
            };
            label = format!("{label} · {} {suffix}", numbers.count(live));
        }
        label
    };
    let text = |key: &str| event[key].as_str();
    Some(match kind {
        SessionEventType::AgentRunStepLimitReached => {
            format!(
                "{} · {}",
                words::STEP_LIMIT_LABEL,
                numbers.count(event["count"].as_u64()?)
            )
        }
        SessionEventType::SessionSpendLimitReached => {
            let amount = event["spendLimitUsdMicros"].as_u64()?;
            let dollars = if (1..=500_000).contains(&amount) {
                format!("0.{:04}", amount.saturating_add(50) / 100)
            } else {
                let cents = amount.saturating_add(5_000) / 10_000;
                format!("{}.{:02}", cents / 100, cents % 100)
            };
            format!("{} · ${dollars}", words::SPEND_LIMIT_LABEL)
        }
        SessionEventType::SessionExchangeEnded => {
            let lead = if text("runId").is_some() && event["turnNumber"].is_u64() {
                format!("{} · exchange", label())
            } else {
                "Exchange".to_owned()
            };
            let mut line = format!("{lead} with {} ended", text("peerName")?);
            if let Some(count) = event["undeliveredMessageCount"]
                .as_u64()
                .filter(|count| *count > 0)
            {
                let noun = if count == 1 { "message" } else { "messages" };
                line = format!("{line} · {} {noun} not delivered", numbers.count(count));
            }
            line
        }
        SessionEventType::AgentTurnInterrupted if text("cause") == Some("spendLimit") => {
            words::SPEND_INTERRUPTION_LABEL.into()
        }
        SessionEventType::AgentTurnInterrupted
            if text("cause").is_none() && text("origin") == Some("provider") =>
        {
            label()
        }
        SessionEventType::AgentChildrenStopped => {
            let label = match text("word")? {
                "stopped" => words::CHILDREN_STOPPED_LABEL,
                "interrupted" => words::CHILDREN_INTERRUPTED_LABEL,
                _ => return None,
            };
            let names = event["names"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            with_detail(label, Some(&names))
        }
        SessionEventType::AgentRunTokenLimitReached => format!(
            "{} · {}",
            words::TOKEN_LIMIT_LABEL,
            compact_count(event["tokenLimit"].as_u64()?)
        ),
        _ => return None,
    })
}

fn agent_message(kind: SessionEventType, event: &Value, for_lead: bool) -> Option<String> {
    let text = |key: &str| event[key].as_str();
    Some(match kind {
        SessionEventType::SessionGoalUpdated if for_lead => match text("status")? {
            "active" if event["replaced"] == true => words::GOAL_UPDATED_LABEL.into(),
            "active" => words::GOAL_SET_LABEL.into(),
            "paused" => words::GOAL_PAUSED_LABEL.into(),
            "blocked" => words::GOAL_BLOCKED_LABEL.into(),
            "budgetLimited" => words::GOAL_BUDGET_LABEL.into(),
            "usageLimited" => words::GOAL_USAGE_LABEL.into(),
            "complete" => words::GOAL_COMPLETED_LABEL.into(),
            "impossible" => with_detail(words::GOAL_IMPOSSIBLE_LABEL, text("reason")),
            _ => return None,
        },
        SessionEventType::SessionGoalCleared if for_lead => words::GOAL_CLEARED_LABEL.into(),
        SessionEventType::ApprovalReviewerFlagged if for_lead => {
            let label = if text("signal") == Some("reviewWarning") {
                words::REVIEW_WARNING_LABEL
            } else {
                words::REVIEW_REQUIRED_LABEL
            };
            with_detail(label, text("text"))
        }
        SessionEventType::AgentTurnRerouted if text("agentId").is_none() || for_lead => {
            let sentence = match text("sentence") {
                Some(sentence) => sentence.to_owned(),
                None => format!("{} to {}", text("fromModel")?, text("toModel")?),
            };
            let detail = text("explanation").or_else(|| match text("cause")? {
                "safety" => Some(match text("safetyCategory") {
                    Some("cyber") => "Safety check · cybersecurity",
                    Some("bio") => "Safety check · biology",
                    _ => "Safety check",
                }),
                "modelUnavailable" => Some("Model unavailable"),
                "modelBlocked" => Some("Model blocked"),
                "outOfCredits" => Some("Out of credits"),
                _ => None,
            });
            with_detail(
                &format!("{} · {sentence}", words::MODEL_SWITCHED_LABEL),
                detail,
            )
        }
        _ => return None,
    })
}

fn with_detail(label: &str, detail: Option<&str>) -> String {
    detail.map_or_else(|| label.to_owned(), |text| format!("{label}\n{text}"))
}

fn process_end(provider: &str, end: &Value) -> String {
    if let Some(code) = end["exitCode"].as_i64() {
        format!("{provider} ended unexpectedly · Exited with code {code}")
    } else if let Some(signal) = end["signal"].as_str() {
        let reason = words::PROCESS_SIGNAL_WORDS
            .iter()
            .find_map(|&(name, words)| (name == signal).then_some(words))
            .unwrap_or(words::UNNAMED_PROCESS_SIGNAL);
        format!("{provider} ended unexpectedly · {reason}")
    } else if let Some(seconds) = end["silentSeconds"].as_u64() {
        let minutes = seconds.saturating_add(30) / 60;
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        format!("{provider} stopped answering · No reply for {minutes} {unit}")
    } else if let Some(line) = end["startFailure"]
        .as_str()
        .and_then(|text| text.lines().next())
    {
        format!("{provider} could not start · {line}")
    } else {
        provider.to_owned()
    }
}

fn notice(event: &Value, for_lead: bool, provider: Option<&str>, settings: &str) -> Option<String> {
    let text = |key: &str| event[key].as_str();
    Some(match text("kind")? {
        kind @ ("toolMemoryCapReached" | "toolMemoryCapUnavailable") => {
            let cause = if kind == "toolMemoryCapReached" {
                "Stopped at"
            } else {
                "Couldn’t apply"
            };
            let amount = byte_quantity(event["capBytes"].as_u64()?);
            format!("{cause} the {amount} memory cap · {}", text("command")?)
        }
        "voiceStarted" => format!(
            "{} · {}",
            match text("voiceKind")? {
                "dictation" => words::VOICE_DICTATE_LABEL,
                "call" => words::VOICE_CALL_LABEL,
                _ => return None,
            },
            match text("mode")? {
                "hold" => words::VOICE_HOLD_HINT,
                "tap" => words::VOICE_TAP_HINT,
                _ => return None,
            }
        ),
        "voiceEnded" => words::VOICE_ENDED_LABEL.into(),
        "goalRead" if for_lead => text("output")?.into(),
        "goalNotMet" if for_lead => words::GOAL_NOT_MET_LABEL.into(),
        "goalCheckUnfinished" if for_lead => words::GOAL_CHECK_UNFINISHED_LABEL.into(),
        "conversationReloaded" => words::CONVERSATION_RELOADED_LABEL.into(),
        "reviewStarted" => {
            let target = match text("target")? {
                "workingTree" => "working tree",
                other => other,
            };
            format!("{} · {target}", words::REVIEW_STARTED_LABEL)
        }
        "reviewFinished" => words::REVIEW_FINISHED_LABEL.into(),
        "outputSpeedUnavailable" => {
            let requested = &event["requested"];
            let declared = &event["declared"];
            if requested["kind"] == "fast" && declared["kind"] == "standard" {
                with_detail(words::FAST_OUTPUT_UNAVAILABLE_LABEL, text("reason"))
            } else {
                let label = format!(
                    "{} · {} → {}",
                    words::OUTPUT_SPEED_CHANGED_LABEL,
                    requested["name"].as_str()?,
                    declared["name"].as_str()?
                );
                with_detail(&label, text("reason"))
            }
        }
        "levelUnavailable" => match text("level")? {
            "sandboxed" => format!(
                "{} could not start its sandbox · commands are blocked",
                provider?
            ),
            level => {
                let name = if level == "readonly" {
                    "Read-only"
                } else {
                    level
                };
                format!("{name} isn't available on this {} account", provider?)
            }
        },
        "steeredWordsBlocked" => with_detail("Blocked by hook", text("words")),
        "requestUpdated" => text("summary")?.to_owned(),
        "chromiumFetching" => format!("Fetching Chromium {}…", text("version")?),
        "distributionRemoved" => format!(
            "{} is no longer on this computer, so this session cannot run.",
            text("distro")?
        ),
        "distributionRestartFailed" => with_detail(
            &format!(
                "{} stopped and could not start again. Restarting Windows usually brings it back.",
                text("distro")?
            ),
            text("error"),
        ),
        "wslNotAnswering" => words::WSL_NOT_ANSWERING_LABEL.into(),
        "providerMissing" => {
            let place = match event.get("place") {
                None => String::new(),
                Some(place) if place == "windows" => " on Windows".into(),
                Some(place) => format!(" in {}", place["distro"].as_str()?),
            };
            format!("{} is not installed{place}.", provider?)
        }
        "providerRestarted" => {
            format!("{}\n{} is back", words::PROVIDER_RESTARTED_LABEL, provider?)
        }
        "providerCrashLoop" => format!(
            "{}\n{}",
            words::PROVIDER_CRASH_LOOP_LABEL,
            process_end(provider?, event)
        ),
        "settingsIgnored" if for_lead => {
            let provider = provider?;
            let fallback = format!("its {settings}");
            let file = text("file").unwrap_or(&fallback);
            if let Some(line) = event["line"].as_u64() {
                format!(
                    "{provider} ignored its {settings} · line {line} of {}",
                    file.rsplit(['/', '\\']).next()?
                )
            } else {
                with_detail(
                    &format!("{provider} ignored {file}"),
                    text("key").or_else(|| text("text")),
                )
            }
        }
        "mainCheckoutOperationAppeared" => main_checkout_operation(text("operation")?)?,
        "worktreeRebuilt" => format!("{} {}", words::WORKTREE_REBUILT_LABEL, text("branch")?),
        "workflowCommand" => text("message")?.to_owned(),
        "capturesLeftBehind" => format!("{} {}", words::CAPTURES_LEFT_BEHIND_LABEL, text("path")?),
        _ => return None,
    })
}

// Use the same units as the transcript. The index separates words at punctuation,
// so a decimal separator is independent of the viewing device's region.
fn byte_quantity(bytes: u64) -> String {
    let mut unit = "B";
    let mut divisor = 1;
    for label in ["KiB", "MiB", "GiB", "TiB"] {
        if bytes / divisor < 1024 {
            break;
        }
        divisor *= 1024;
        unit = label;
    }
    let tenths = bytes.saturating_mul(10).saturating_add(divisor / 2) / divisor;
    if divisor == 1 || tenths >= 1000 {
        format!("{} {unit}", bytes.saturating_add(divisor / 2) / divisor)
    } else {
        format!("{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

fn compact_count(count: u64) -> String {
    let mut unit = "";
    let mut divisor = 1;
    for label in ["K", "M", "B", "T"] {
        if count.saturating_add(divisor / 2) / divisor < 1000 {
            break;
        }
        divisor *= 1000;
        unit = label;
    }
    let tenths = count.saturating_mul(10).saturating_add(divisor / 2) / divisor;
    if divisor == 1 || tenths >= 100 || tenths.is_multiple_of(10) {
        format!("{}{unit}", count.saturating_add(divisor / 2) / divisor)
    } else {
        format!("{}.{}{unit}", tenths / 10, tenths % 10)
    }
}

fn main_checkout_operation(word: &str) -> Option<String> {
    let operation = match word {
        "cherryPick" => "Cherry-pick",
        "merge" => "Merge",
        "rebase" => "Rebase",
        "bisect" => "Bisect",
        "revert" => "Revert",
        _ => return None,
    };
    Some(format!(
        "{operation} {}",
        words::MAIN_CHECKOUT_OPERATION_LABEL
    ))
}

fn git(event: &Value) -> Option<String> {
    let text = |key: &str| event[key].as_str();
    Some(match text("cause")? {
        "committed" => format!("Committed · {} · {}", text("shortId")?, text("subject")?),
        "pushed" => "Pushed".into(),
        "pulled" => "Pulled".into(),
        "failed" => with_detail(&format!("{} failed", text("action")?), text("detail")),
        cause @ ("pullRequestOpened" | "reviewPosted") => {
            let prefix = if text("hostKind") == Some("gitlab") {
                "MR !"
            } else {
                "PR #"
            };
            let request = format!("{prefix}{}", event["requestNumber"].as_u64()?);
            if cause == "pullRequestOpened" {
                format!("{request} opened")
            } else {
                match text("verdict")? {
                    "approve" => format!("{request} approved"),
                    "comment" => format!("Commented on {request}"),
                    "requestChanges" => format!("Changes requested on {request}"),
                    _ => return None,
                }
            }
        }
        _ => return None,
    })
}

// Keep the transcript's single completion line and its disclosed skips searchable. Never
// index a folded message's words, the returned draft, or a refusal shown only at the action.
fn restore(event: &Value, numbers: &LocalNumberFormat) -> Option<String> {
    let result = &event["result"];
    if result["outcome"] != "restoreFinished" {
        return None;
    }
    let restored = result["restored"].as_str()?;
    let files = &result["files"];
    let count = files["restoredFileCount"].as_u64().unwrap_or_default();
    let skipped = files["skipped"].as_array().map_or(&[][..], Vec::as_slice);
    let failures = &result["failures"];
    if restored == "nothing" {
        let mut parts = vec!["Undo failed"];
        for part in ["conversation", "files", "resend"] {
            if let Some(reason) = failures[part]["reason"].as_str()
                && !parts[1..].contains(&reason)
            {
                parts.push(reason);
            }
        }
        if result["resend"] == "returned" {
            parts.push("Edited message returned to draft");
        }
        return Some(parts.join(" · "));
    }
    let failure = failures["files"]["reason"].as_str();
    let incomplete = failure.is_some() || !skipped.is_empty();
    let mut parts = Vec::new();
    if let Some(reason) = failures["resend"]["reason"].as_str() {
        parts.push(format!("Resend failed · {reason}"));
        if restored == "conversationAndFiles" && count > 0 && !incomplete {
            parts.push("conversation and files restored".into());
        } else if restored != "files" {
            parts.push("conversation restored".into());
        }
    } else if result["resend"] == "returned" {
        parts.push("Edited message returned to draft".into());
    }
    if incomplete {
        if count > 0 {
            let lines = files["restoredLineCount"].as_u64()?;
            let file = if count == 1 { "file" } else { "files" };
            let line = if lines == 1 { "line" } else { "lines" };
            parts.push(format!(
                "Put back {} {file} · {} {line}",
                numbers.count(count),
                numbers.count(lines)
            ));
        }
        if !skipped.is_empty() {
            parts.push(format!("{} skipped", numbers.count(skipped.len() as u64)));
        }
    } else if restored == "files" {
        if count == 0 {
            parts.push("No files to restore".into());
        } else {
            let mut point = event["snapshotName"].as_str()?.to_owned();
            if point.starts_with("Before ") || point.starts_with("After ") {
                point[..1].make_ascii_lowercase();
            }
            parts.push(format!("Files restored to {point}"));
        }
    }
    if let Some(reason) = failure {
        let label = if count > 0 {
            "Files not fully restored"
        } else {
            "Files not restored"
        };
        parts.push(format!("{label} · {reason}"));
    }
    if let Some(reason) = failures["conversation"]["reason"].as_str() {
        parts.push(format!("conversation not restored · {reason}"));
    }
    if parts.is_empty() {
        return None;
    }
    let mut text = parts.join(" · ");
    for file in skipped {
        let reason: SessionRestoreSkipReason =
            serde_json::from_value(file["reason"].clone()).ok()?;
        text.push_str(&format!(
            "\n{} · {}",
            file["path"].as_str()?,
            reason.label()
        ));
    }
    Some(text)
}
