//! Match native reports to one helper invocation before its route retires.

use std::sync::Arc;

use super::{ClaudeConfirmedEnd, ClaudeRoutedObservation, complete_helper};
use crate::session::state::{
    ClaudeHelperLaunch, ClaudeHelperTask, ClaudeHelperWait, ClaudeRegisteredHelper,
    ClaudeRoutableFrame, ClaudeSessionRoutingBand,
};
use crate::session::transport::declarations::{
    ClaudeHelperCounts, ClaudeHelperTaskRuns, ClaudeInboundFrameObservation,
};

impl ClaudeRegisteredHelper {
    pub(super) fn confirmed_end(&self, frame_kind: &'static str) -> Option<ClaudeConfirmedEnd> {
        Some(ClaudeConfirmedEnd {
            run: self.run.clone(),
            outcome: self.terminal?,
            frame_kind,
            backgrounded: Arc::clone(&self.backgrounded),
        })
    }

    // Agent output belongs to the launch, never a replacement.
    pub(super) fn matches_result(&self, helper: &str, frame: &ClaudeRoutableFrame) -> bool {
        let observation = &frame.frame.observation;
        !self.resumed
            && self.launcher == frame.thread_id
            && observation.completed_helper_id.as_deref() == Some(helper)
            && matches!(observation.answered_call_ids.as_slice(), [call] if self.launch.parent() == Some(call.as_str()))
    }

    // Message frames use the first parent. Task events instead name the current call.
    pub(super) fn matches_event(&self, run: Option<&str>, call: Option<&str>) -> bool {
        if let (Some(call), Some(current)) = (call, self.current_call.as_deref())
            && call != current
        {
            return false;
        }
        match run {
            Some(id) => self.run.matches(id),
            None if self.resumed => {
                !self.run.is_numbered()
                    && call.is_some()
                    && call == self.current_call.as_deref()
                    && call != self.launch.parent()
            }
            None => call.is_none() || self.current_call.is_some(),
        }
    }
}

impl ClaudeHelperTask {
    // The first numbered report can identify a start whose own run id was omitted.
    fn observe_run(&mut self, run_id: &str, can_identify_start: bool) -> bool {
        let order = self.latest.observe(run_id);
        if order.is_lt() {
            return false;
        }
        if can_identify_start
            && let Some(registered) = &mut self.registered
            && !registered.run.is_numbered()
        {
            // The previous run's last id can be replayed after an unnumbered resume.
            if order.is_eq() {
                return false;
            }
            if self.background.as_ref() == Some(&registered.run) {
                self.background = Some(self.latest.clone());
            }
            registered.run = self.latest.clone();
        }
        true
    }
}

/// Reject stale reports before they can alter the wait, progress, or the child route.
pub(super) fn accept(
    band: &mut ClaudeSessionRoutingBand,
    observation: &ClaudeInboundFrameObservation,
) -> bool {
    let Some(ClaudeHelperTaskRuns::Event {
        task_id,
        run_id,
        call_id,
        terminal,
        clears_terminal,
    }) = &observation.helper_task_runs
    else {
        return true;
    };
    let Some(task) = band.helper_tasks.get_mut(task_id) else {
        return true;
    };
    let is_start = observation.frame_kind == "system/task_started";
    let notification = observation.frame_kind == "system/task_notification";
    let is_ending = terminal.is_some() || notification;
    // A replacement can be listed first. A terminal report naming the registered
    // invocation still belongs to it until the replacement actually starts.
    if let Some(id) = run_id
        && !(is_ending
            && task
                .registered
                .as_ref()
                .is_some_and(|start| start.run.matches(id)))
    {
        let is_active = band.router.child_attribution_for(task_id).is_some();
        if !task.observe_run(id, is_active || is_ending) {
            return false;
        }
    }
    let Some(start) = task.registered.as_mut() else {
        return true;
    };
    if is_start {
        return true;
    }
    // Older CLIs may identify the notification by task alone. Any supplied
    // call must still match, including after an unnumbered resume.
    if notification && !task.latest.is_numbered() && run_id.is_none() && call_id.is_none() {
        // A typed root's original notification has exactly this shape. Its
        // wake has a new call, so a replay cannot be distinguished without it.
        return !(matches!(start.launch, ClaudeHelperLaunch::Command) && start.resumed);
    }
    if !start.matches_event(run_id.as_deref(), call_id.as_deref())
        || (run_id.is_none() && start.run != task.latest)
    {
        return false;
    }
    if terminal.is_some() || *clears_terminal {
        start.terminal = *terminal;
    }
    let backgrounded = observation.backgrounded_helper_id.is_some();
    if *clears_terminal || (backgrounded && terminal.is_none()) {
        start.background_removed = false;
    }
    if backgrounded && !start.background_removed {
        task.background = Some(start.run.clone());
    }
    true
}

/// The list and status can arrive in either order. A paused task can also
/// disappear, so neither fact alone replaces the notification.
pub(super) fn observe_ends(
    band: &mut ClaudeSessionRoutingBand,
    report: &ClaudeHelperTaskRuns,
    routed: &mut ClaudeRoutedObservation,
) {
    let entries = match report {
        ClaudeHelperTaskRuns::Listed(entries) => entries,
        ClaudeHelperTaskRuns::Event {
            task_id, terminal, ..
        } => {
            if terminal.is_some() {
                confirm_end(band, task_id, "system/task_updated", routed);
            }
            return;
        }
    };
    band.helper_tasks
        .retain(|id, task| task.registered.is_some() || entries.contains_key(id));
    for (task_id, run_id) in entries {
        let task = band.helper_tasks.entry(task_id.clone()).or_default();
        if let Some(run) = run_id
            && !task.observe_run(run, band.router.child_attribution_for(task_id).is_some())
        {
            continue;
        }
        // An unnumbered reappearance contradicts absence but cannot establish
        // membership for a numbered run.
        if let Some(start) = &mut task.registered
            && (run_id.is_none() || start.run == task.latest)
        {
            start.background_removed = false;
        }
        if run_id.is_some() || !task.latest.is_numbered() {
            task.background = Some(task.latest.clone());
        }
    }
    let mut removed = Vec::new();
    for (id, task) in &mut band.helper_tasks {
        let Some(start) = &mut task.registered else {
            continue;
        };
        if entries.contains_key(id) || task.background.take().as_ref() != Some(&start.run) {
            continue;
        }
        start.background_removed = true;
        if start.terminal.is_some() {
            removed.push(id.clone());
        }
    }
    for id in removed {
        confirm_end(band, &id, "system/background_tasks_changed", routed);
    }
}

fn confirm_end(
    band: &mut ClaudeSessionRoutingBand,
    id: &str,
    frame_kind: &'static str,
    routed: &mut ClaudeRoutedObservation,
) {
    let fork_owned = band.owns_fork_helper(id);
    let Some(start) = band
        .helper_tasks
        .get_mut(id)
        .and_then(|task| task.registered.as_mut())
    else {
        return;
    };
    let Some(end) = start.confirmed_end(frame_kind) else {
        return;
    };
    if start.wait == ClaudeHelperWait::Replay {
        return;
    }
    if start.wait == ClaudeHelperWait::Outcome {
        // The matching foreground answer already retired the reader route.
        start.wait = ClaudeHelperWait::None;
    } else if start.background_removed && band.router.child_attribution_for(id).is_some() {
        if fork_owned
            && !start.final_text
            && end.outcome == crate::event_normalizer::ClaudeHelperOutcome::Completed
            && let Some(fork) = &mut band.command_fork
        {
            start.wait = ClaudeHelperWait::Replay;
            fork.defer_removal(id, end);
            return;
        }
        let call = start.current_call.clone();
        complete_helper(band, id, call, routed);
    } else {
        return;
    }
    routed.confirmed_ends.insert(id.to_owned(), end);
}

/// Read one cumulative display snapshot, including a late result for the same launch.
pub(super) fn progress(
    band: &mut ClaudeSessionRoutingBand,
    frame: &ClaudeRoutableFrame,
) -> Option<(String, ClaudeHelperCounts)> {
    let observation = &frame.frame.observation;
    let counts = observation.helper_counts?;
    let helper = match observation.helper_task_runs.as_ref() {
        Some(ClaudeHelperTaskRuns::Event {
            task_id,
            call_id,
            run_id,
            ..
        }) => {
            let start = band.helper_tasks.get(task_id)?.registered.as_ref()?;
            if !start.matches_event(run_id.as_deref(), call_id.as_deref()) {
                return None;
            }
            if observation.frame_kind == "system/task_progress"
                && band.router.child_attribution_for(task_id).is_none()
            {
                return None;
            }
            task_id
        }
        None => {
            // A successful Agent result may follow the task's notification. Only the
            // original caller can supply it, and never for a resumed invocation.
            let id = observation.completed_helper_id.as_ref()?;
            let start = band.helper_tasks.get(id)?.registered.as_ref()?;
            if !start.matches_result(id, frame) {
                return None;
            }
            id
        }
        Some(ClaudeHelperTaskRuns::Listed(_)) => return None,
    };
    let start = band.helper_tasks.get_mut(helper)?.registered.as_mut()?;
    if start.counts.is_some_and(|previous| {
        counts == previous || counts.tokens < previous.tokens || counts.tools < previous.tools
    }) {
        return None;
    }
    start.counts = Some(counts);
    Some((helper.clone(), counts))
}
