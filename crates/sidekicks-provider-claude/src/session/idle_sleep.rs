//! A Claude Code session's idle sleep, the driver's half: the holds only Claude Code keeps (the
//! requests it holds open on the person, a running side question, and the wake-ups and jobs its
//! `ScheduleWakeup`, `CronCreate`, `CronDelete` and `CronList` calls keep, read from their results
//! as the session's frames arrive, and the list of the session's jobs Claude Code reports as each
//! turn ends), the stop that closes the process's input and keeps its conversation, and the wake
//! that resumes that conversation as it ran. A job ends only on Claude Code's word: its
//! `CronDelete`, a `CronList` or a turn end's list that leaves it out, or a process that comes up
//! at or after its expiry, which Claude Code's resume leaves out; a list with an entry that does
//! not read changes nothing. Each change of the fires kept has the idle sleep store them.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, Weak};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::idle_sleep::{IdleSleepHolds, KeptSchedule, SessionSleepState};
use sidekicks_provider::driver::session_control::ResumeSessionParams;
use sidekicks_provider::lenient_json::{LenientElement, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::session_schedule_store::SessionScheduleStore;
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use crate::delivery::messages::ClaudeMessageFrame;
use crate::lifecycle::ClaudeDriver;
use crate::session::slots::ClaudeSlotReading;
use crate::session::transport::channel::ClaudeProcessChannel;

/// Claude Code's tool that schedules the session's next wake-up, which its process loses when it
/// stops.
const SCHEDULE_WAKEUP_TOOL: &str = "ScheduleWakeup";

/// Claude Code's tool that makes a job, which a resume of the conversation restores.
const CRON_CREATE_TOOL: &str = "CronCreate";

/// Claude Code's tool that deletes a job by its id.
const CRON_DELETE_TOOL: &str = "CronDelete";

/// Claude Code's tool that lists every job the session keeps.
const CRON_LIST_TOOL: &str = "CronList";

/// What the driver keeps of each Claude Code session's idle sleep, across its processes and its
/// sleeps, until the session closes; a job stays until Claude Code says it is gone.
pub(crate) struct ClaudeIdleSleep {
    sessions: Mutex<HashMap<SessionId, SessionSleep>>,
    // The idle sleep's store, called as a session's kept fires change.
    schedule_stores: Arc<PortRegistration<Arc<dyn SessionScheduleStore>>>,
}

// One session's holds and, while it sleeps, the resume that wakes it.
#[derive(Default)]
struct SessionSleep {
    // When each pending wake-up fires.
    wakeups: Vec<Timestamp>,
    // The jobs the session keeps, in their key's order, so the same set always reads alike and
    // its stored rows are not rewritten.
    jobs: BTreeMap<JobKey, KeptJob>,
    // The calls whose result has not come yet, by their tool-use id.
    pending_calls: HashMap<String, PendingScheduleCall>,
    // The side questions running.
    side_questions: usize,
    // Set from the start of the session's stop until a process of it is up again.
    resume_on_wake: Option<ResumeSessionParams>,
    // The session's process last brought up, the one whose turn ends report its jobs.
    bound_process: Option<Weak<dyn ClaudeProcessChannel>>,
    // Whether Claude Code listed the session's jobs since its process was last brought up, so a
    // stored job the list left out is not restored after it.
    has_listed_since_bring_up: bool,
    // The lists with an entry that does not read since the last that read, so a run of them is
    // logged once.
    list_failures: FailureEpisode,
}

// A list of the session's jobs with an entry that does not read, which changes nothing; logged
// where it begins a run of such lists.
struct UnreadableList {
    is_first: bool,
}

// A job's key: its Claude Code id, or its place in the stored schedules where no id was kept;
// ordered by id, then by place.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum JobKey {
    ClaudeCodeId(String),
    StoredPlace(usize),
}

// One job, as its making and the latest list told it.
#[derive(PartialEq)]
struct KeptJob {
    cron: String,
    is_recurring: bool,
    next_fire_at: Option<Timestamp>,
    expires_at: Option<Timestamp>,
}

// A call of one of the scheduling tools, kept until its result comes.
enum PendingScheduleCall {
    Wakeup,
    CronCreate { cron: String },
    CronDelete { job_id: String },
    CronList,
}

/// A side question running on a session, which holds it awake until dropped.
pub(crate) struct ClaudeSideQuestionHold {
    sleep: Arc<ClaudeIdleSleep>,
    session_id: SessionId,
}

// The members of a scheduling call's input that are read.
#[derive(Default, Deserialize)]
struct ScheduleCallInput {
    #[serde(default, deserialize_with = "read_lenient")]
    cron: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
}

// The one member of a turn end's hook input that is read: Claude Code's list of the session's
// jobs, every element kept so one that does not read is seen. Every other member, the turn's last
// message among them, is skipped unkept.
#[derive(Deserialize)]
struct TurnEndInput {
    #[serde(default, deserialize_with = "read_lenient")]
    session_crons: Option<LenientList<LenientElement<SessionCron>>>,
}

// One job of a turn end's list, its prompt left unread.
#[derive(Deserialize)]
struct SessionCron {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    schedule: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    recurring: Option<bool>,
}

// One job of a list Claude Code reports of the session's jobs, a `CronList` result's or a turn
// end's.
struct ListedJob<'list> {
    id: &'list str,
    cron: &'list str,
    is_recurring: bool,
    next_fire_at: Option<Timestamp>,
}

lenient_object!(SessionCron);

impl ClaudeIdleSleep {
    /// The idle sleep, storing each session's changed fires through `schedule_stores`.
    pub(crate) fn new(
        schedule_stores: Arc<PortRegistration<Arc<dyn SessionScheduleStore>>>,
    ) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            schedule_stores,
        }
    }

    /// Reads the scheduling calls and their results out of one frame of the session's process:
    /// an `assistant` frame's calls of the scheduling tools, kept until their result comes, and a
    /// `user` frame's result of one of them, applied once it succeeded. A turn's `system/init`
    /// lets go the wake-ups and one-shot jobs whose fire is already past, since the turn they
    /// started holds the session itself; no frame ends a recurring job but a `CronDelete` or a
    /// `CronList` result. Frames are untrusted: one that reads otherwise changes nothing.
    pub(crate) fn observe_frame(&self, session_id: SessionId, frame_kind: &str, text: &str) {
        match frame_kind {
            "assistant" if mentions_schedule_tool(text) => {
                let calls = read_schedule_calls(text);
                if !calls.is_empty() {
                    lock(&self.sessions)
                        .entry(session_id)
                        .or_default()
                        .pending_calls
                        .extend(calls);
                }
            }
            "user" => {
                let is_waiting = lock(&self.sessions)
                    .get(&session_id)
                    .is_some_and(|session| !session.pending_calls.is_empty());
                if !is_waiting {
                    return;
                }
                let Ok(frame) = serde_json::from_str::<ClaudeMessageFrame>(text) else {
                    return;
                };
                let applied = {
                    let mut sessions = lock(&self.sessions);
                    let Some(session) = sessions.get_mut(&session_id) else {
                        return;
                    };
                    let Some((call, is_error)) =
                        frame.tool_results().find_map(|(call_id, is_error)| {
                            Some((session.pending_calls.remove(call_id)?, is_error))
                        })
                    else {
                        return;
                    };
                    if is_error {
                        return;
                    }
                    let Some(output) = frame
                        .tool_use_result()
                        .and_then(|output| serde_json::from_str::<Value>(output.get()).ok())
                    else {
                        return;
                    };
                    session.apply(call, &output, Timestamp::now())
                };
                match applied {
                    Ok(is_changed) => self.store_if_changed(session_id, is_changed),
                    Err(unreadable) => unreadable.report(session_id),
                }
            }
            "system/init" => {
                let is_changed = lock(&self.sessions)
                    .get_mut(&session_id)
                    .is_some_and(|session| session.release_fired(Timestamp::now()));
                self.store_if_changed(session_id, is_changed);
            }
            _ => {}
        }
    }

    /// The process of the session ended: the wake-ups it kept and the calls it never answered are
    /// gone with it, and the jobs a resume restores stay.
    pub(crate) fn note_process_ended(&self, session_id: SessionId) {
        let is_changed = lock(&self.sessions)
            .get_mut(&session_id)
            .is_some_and(|session| {
                session.pending_calls.clear();
                let had_wakeups = !session.wakeups.is_empty();
                session.wakeups.clear();
                had_wakeups
            });
        self.store_if_changed(session_id, is_changed);
    }

    /// The session's process `channel`, whose bring-up began at `now`, is up: it is the one whose
    /// turn ends report the session's jobs, the session no longer sleeps, and it holds no
    /// recurring job whose expiry is at or before that, since Claude Code's resume leaves such a
    /// job out; one expiring during the bring-up is kept, so the session is held longer rather
    /// than losing a job Claude Code restored.
    pub(crate) fn note_awake(
        &self,
        session_id: SessionId,
        channel: &Arc<dyn ClaudeProcessChannel>,
        now: Timestamp,
    ) {
        let is_changed = {
            let mut sessions = lock(&self.sessions);
            let session = sessions.entry(session_id).or_default();
            session.resume_on_wake = None;
            session.bound_process = Some(Arc::downgrade(channel));
            session.has_listed_since_bring_up = false;
            let held_jobs = session.jobs.len();
            session.jobs.retain(|_, job| !job.is_expired_recurring(now));
            session.jobs.len() != held_jobs
        };
        self.store_if_changed(session_id, is_changed);
    }

    /// Takes the list of the session's jobs Claude Code reports as a turn of `channel` ends, its
    /// whole set of them, which replaces the jobs kept as a `CronList` result does. It changes
    /// nothing where the list is absent or not an array, where any entry does not read, which is
    /// logged where it begins a run of such lists, where `channel` is not the session's process
    /// last brought up, or for a session no longer followed.
    pub(crate) fn take_turn_end_jobs(
        &self,
        session_id: SessionId,
        channel: &Arc<dyn ClaudeProcessChannel>,
        input: Option<&RawValue>,
    ) {
        let Some(LenientList(crons)) = input
            .and_then(|input| serde_json::from_str::<TurnEndInput>(input.get()).ok())
            .and_then(|input| input.session_crons)
        else {
            return;
        };
        let listed = crons
            .iter()
            .map(|LenientElement(entry)| {
                let entry = entry.as_ref()?;
                Some(ListedJob {
                    id: entry.id.as_deref()?,
                    cron: entry.schedule.as_deref()?,
                    is_recurring: read_recurring(entry.recurring),
                    next_fire_at: None,
                })
            })
            .collect::<Option<Vec<_>>>();
        let taken = {
            let mut sessions = lock(&self.sessions);
            let Some(session) = sessions.get_mut(&session_id) else {
                return;
            };
            let is_bound = session
                .bound_process
                .as_ref()
                .is_some_and(|bound| Weak::ptr_eq(bound, &Arc::downgrade(channel)));
            if !is_bound {
                return;
            }
            match listed {
                Some(listed) => Ok(session.replace_jobs(listed)),
                None => Err(session.refuse_list()),
            }
        };
        match taken {
            Ok(is_changed) => self.store_if_changed(session_id, is_changed),
            Err(unreadable) => unreadable.report(session_id),
        }
    }

    /// Keeps the resume that wakes the session, whose stop begins now.
    pub(crate) fn keep_for_wake(&self, session_id: SessionId, resume: ResumeSessionParams) {
        lock(&self.sessions)
            .entry(session_id)
            .or_default()
            .resume_on_wake = Some(resume);
    }

    /// The resume that wakes the session; `None` while it is not asleep. It stays kept until a
    /// process of the session is up, so a wake that failed is tried again by the next.
    pub(crate) fn resume_for_wake(&self, session_id: SessionId) -> Option<ResumeSessionParams> {
        lock(&self.sessions)
            .get(&session_id)?
            .resume_on_wake
            .clone()
    }

    /// Whether the session is asleep or its stop for the sleep has begun.
    pub(crate) fn is_asleep(&self, session_id: SessionId) -> bool {
        lock(&self.sessions)
            .get(&session_id)
            .is_some_and(|session| session.resume_on_wake.is_some())
    }

    /// Holds the session awake for a side question until the hold drops.
    pub(crate) fn hold_side_question(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> ClaudeSideQuestionHold {
        lock(&self.sessions)
            .entry(session_id)
            .or_default()
            .side_questions += 1;
        ClaudeSideQuestionHold {
            sleep: Arc::clone(self),
            session_id,
        }
    }

    /// Takes the schedules the daemon stored for a session it found asleep after its own restart,
    /// as of `now`, the instant its resume began: each recurring job not yet expired with the
    /// expiry it was stored with, if any, and each single fire with a job id still ahead as a
    /// one-shot job, since the resume restores jobs and no wake-up and leaves out a recurring job
    /// already expired. A job the session already knows by its id takes the stored expiry and next
    /// run it lacks, and any other stored job is added, keyed by its Claude Code id or by its place
    /// where none was kept, only while Claude Code has not listed the session's jobs since the
    /// bring-up, whose list it would otherwise undo.
    pub(crate) fn seed_schedules(
        &self,
        session_id: SessionId,
        schedules: Vec<KeptSchedule>,
        now: Timestamp,
    ) {
        let is_changed = lock(&self.sessions)
            .entry(session_id)
            .or_default()
            .merge_stored(schedules, now);
        self.store_if_changed(session_id, is_changed);
    }

    /// Forgets a closed session.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.sessions).remove(&session_id);
    }

    /// A provider hold can end without writing a session event.
    pub(crate) fn hold_released(&self, session_id: SessionId) {
        if let Some(store) = self.schedule_stores.port() {
            store.hold_released(session_id);
        }
    }

    // Has the idle sleep store the session's kept schedules once its fires changed, called with
    // the lock let go. With no store registered, as in the driver's own tests, the idle sleep's
    // next check stores them.
    fn store_if_changed(&self, session_id: SessionId, is_changed: bool) {
        if is_changed && let Some(store) = self.schedule_stores.port() {
            store.store_schedules(session_id);
        }
    }

    // The session's holds as of `now`. No time ends a job here: each stays until its `CronDelete`,
    // a list that leaves it out, or a process that comes up past its expiry.
    fn holds(&self, session_id: SessionId, open_requests: u32, now: Timestamp) -> IdleSleepHolds {
        let sessions = lock(&self.sessions);
        let Some(session) = sessions.get(&session_id) else {
            return IdleSleepHolds {
                open_requests,
                ..IdleSleepHolds::default()
            };
        };
        IdleSleepHolds {
            open_requests,
            is_side_question_running: session.side_questions > 0,
            schedules: session.kept_schedules(now),
        }
    }
}

impl Drop for ClaudeSideQuestionHold {
    fn drop(&mut self) {
        if let Some(session) = lock(&self.sleep.sessions).get_mut(&self.session_id) {
            session.side_questions = session.side_questions.saturating_sub(1);
        }
        self.sleep.hold_released(self.session_id);
    }
}

impl SessionSleep {
    // Applies one call's successful `output`, read at `now`; answers whether its fires changed, or
    // a `CronList` result with an entry that does not read.
    fn apply(
        &mut self,
        call: PendingScheduleCall,
        output: &Value,
        now: Timestamp,
    ) -> Result<bool, UnreadableList> {
        Ok(match call {
            PendingScheduleCall::Wakeup => {
                if output.get("stopped").and_then(Value::as_bool) == Some(true) {
                    let had_wakeups = !self.wakeups.is_empty();
                    self.wakeups.clear();
                    had_wakeups
                } else if let Some(fires_at) = read_epoch_milliseconds(output.get("scheduledFor")) {
                    self.wakeups.push(fires_at);
                    true
                } else {
                    false
                }
            }
            PendingScheduleCall::CronCreate { cron } => {
                let Some(job_id) = output.get("id").and_then(Value::as_str) else {
                    return Ok(false);
                };
                let is_recurring = read_recurring(output.get("recurring").and_then(Value::as_bool));
                let job = KeptJob {
                    cron,
                    is_recurring,
                    next_fire_at: read_epoch_milliseconds(output.get("nextFireAt")),
                    // Only a recurring job expires; a one-shot job is done once it runs.
                    expires_at: read_job_expiry(output, now).filter(|_| is_recurring),
                };
                let key = JobKey::ClaudeCodeId(job_id.to_owned());
                if self.jobs.get(&key) == Some(&job) {
                    return Ok(false);
                }
                self.jobs.insert(key, job);
                true
            }
            PendingScheduleCall::CronDelete { job_id } => {
                self.jobs.remove(&JobKey::ClaudeCodeId(job_id)).is_some()
            }
            PendingScheduleCall::CronList => {
                let Some(jobs) = output.get("jobs").and_then(Value::as_array) else {
                    return Ok(false);
                };
                let Some(listed) = jobs.iter().map(read_listed_job).collect::<Option<Vec<_>>>()
                else {
                    return Err(self.refuse_list());
                };
                self.replace_jobs(listed)
            }
        })
    }

    // Notes a list with an entry that does not read, which changes nothing.
    fn refuse_list(&self) -> UnreadableList {
        UnreadableList {
            is_first: self.list_failures.is_first_failure(),
        }
    }

    // Replaces the session's jobs with `listed`, Claude Code's whole set of them, and answers
    // whether they changed: a job already kept keeps the expiry its making named, which no list
    // states, and its stated next run where the list states none. A one-shot entry that states no
    // time and that the session never kept, such as a wake-up, which its own result holds by its
    // time, is no job here. A job a list leaves out is gone.
    fn replace_jobs(&mut self, listed: Vec<ListedJob<'_>>) -> bool {
        let jobs: BTreeMap<JobKey, KeptJob> = listed
            .into_iter()
            .filter_map(|listed_job| {
                let key = JobKey::ClaudeCodeId(listed_job.id.to_owned());
                let known = self.jobs.get(&key);
                if !listed_job.is_recurring && known.is_none() && listed_job.next_fire_at.is_none()
                {
                    return None;
                }
                let job = KeptJob {
                    cron: listed_job.cron.to_owned(),
                    is_recurring: listed_job.is_recurring,
                    next_fire_at: listed_job
                        .next_fire_at
                        .or_else(|| known.and_then(|known| known.next_fire_at)),
                    // Only a recurring job expires; a one-shot job is done once it runs.
                    expires_at: known
                        .and_then(|known| known.expires_at)
                        .filter(|_| listed_job.is_recurring),
                };
                Some((key, job))
            })
            .collect();
        self.has_listed_since_bring_up = true;
        self.list_failures.mark_succeeded();
        let is_changed = jobs != self.jobs;
        self.jobs = jobs;
        is_changed
    }

    // Merges the schedules stored for the session, as `seed_schedules` says, as of `now`; answers
    // whether the jobs kept changed.
    fn merge_stored(&mut self, schedules: Vec<KeptSchedule>, now: Timestamp) -> bool {
        let mut is_changed = false;
        let can_add = !self.has_listed_since_bring_up;
        for (index, schedule) in schedules.into_iter().enumerate() {
            let Some((job_id, stored)) = read_stored_job(schedule, now) else {
                continue;
            };
            // A job stored with no Claude Code id is keyed by its place, which keeps it apart.
            let key = job_id.map_or(JobKey::StoredPlace(index), JobKey::ClaudeCodeId);
            match self.jobs.get_mut(&key) {
                Some(known) => is_changed |= known.take_stored_facts(&stored),
                None if can_add => {
                    self.jobs.insert(key, stored);
                    is_changed = true;
                }
                None => {}
            }
        }
        is_changed
    }

    // A turn began at `now`: each wake-up and one-shot job whose fire is already past started it
    // or an earlier one. A recurring job stays, whatever its expiry. Answers whether any went.
    fn release_fired(&mut self, now: Timestamp) -> bool {
        let held = (self.wakeups.len(), self.jobs.len());
        self.wakeups.retain(|fires_at| *fires_at > now);
        self.jobs.retain(|_, job| {
            job.is_recurring || job.next_fire_at.is_none_or(|fires_at| fires_at > now)
        });
        held != (self.wakeups.len(), self.jobs.len())
    }

    // The timed fires the session keeps as of `now`: each wake-up and one-shot job a single fire,
    // a recurring job by its schedule, its next fire named only while it is still ahead.
    fn kept_schedules(&self, now: Timestamp) -> Vec<KeptSchedule> {
        let wakeups = self.wakeups.iter().map(|fires_at| KeptSchedule::Once {
            fires_at: *fires_at,
            job_id: None,
        });
        let jobs = self.jobs.iter().map(|(key, job)| {
            let job_id = match key {
                JobKey::ClaudeCodeId(job_id) => Some(job_id.clone()),
                JobKey::StoredPlace(_) => None,
            };
            let mut schedule = job.kept_schedule(job_id);
            // A stated fire already past is neither stored nor named missed.
            if let KeptSchedule::Recurring { next_fire_at, .. } = &mut schedule {
                *next_fire_at = next_fire_at.filter(|fires_at| *fires_at > now);
            }
            schedule
        });
        wakeups.chain(jobs).collect()
    }
}

impl UnreadableList {
    // Logs the list where it begins a run of such lists of `session_id`.
    fn report(self, session_id: SessionId) {
        if self.is_first {
            tracing::warn!(
                session_id = %session_id,
                "a list of a session's jobs from Claude Code has an entry that does not read; the \
                 session's jobs are held as last known"
            );
        }
    }
}

impl KeptJob {
    // The job as a timed fire under `job_id`: a one-shot job a single fire, a recurring job by its
    // schedule with its next fire as Claude Code last stated it, past or not.
    fn kept_schedule(&self, job_id: Option<String>) -> KeptSchedule {
        match (self.is_recurring, self.next_fire_at) {
            (false, Some(fires_at)) => KeptSchedule::Once { fires_at, job_id },
            // A one-shot job whose fire Claude Code did not say is kept by its schedule, which
            // holds the session until Claude Code says the job is gone.
            (true, _) | (false, None) => KeptSchedule::Recurring {
                cron: self.cron.clone(),
                next_fire_at: self.next_fire_at,
                expires_at: self.expires_at,
                job_id,
            },
        }
    }

    // Whether the job is a recurring one whose expiry is at or before `now`.
    fn is_expired_recurring(&self, now: Timestamp) -> bool {
        self.is_recurring && self.expires_at.is_some_and(|expires_at| expires_at <= now)
    }

    // Takes the expiry and next run `stored` holds where this job has none, an expiry only for a
    // recurring job; answers whether either was taken.
    fn take_stored_facts(&mut self, stored: &KeptJob) -> bool {
        let taken = (
            self.expires_at
                .or(stored.expires_at.filter(|_| self.is_recurring)),
            self.next_fire_at.or(stored.next_fire_at),
        );
        let is_changed = taken != (self.expires_at, self.next_fire_at);
        (self.expires_at, self.next_fire_at) = taken;
        is_changed
    }
}

impl ClaudeDriver {
    /// The holds only Claude Code keeps on the session: the requests it holds open on the person,
    /// its background work other than commands (a tool server's call, a helper's or a workflow's
    /// task), a side question running, and the wake-ups and jobs its calls keep. A session the
    /// driver holds nothing for answers no hold.
    pub(crate) fn idle_sleep_holds(&self, session_id: SessionId) -> IdleSleepHolds {
        let Some(parts) = self.composed_parts() else {
            return IdleSleepHolds::default();
        };
        let task_services = &parts.establishment.task_services;
        // Background work holds the session as an open request does: a stop would kill it.
        let background_work = task_services
            .streams
            .get(session_id)
            .map_or(0, |stream| stream.background_work());
        let open_requests = task_services
            .requests
            .open_request_count(session_id)
            .saturating_add(u32::try_from(background_work).unwrap_or(u32::MAX));
        parts.establishment.task_services.idle_sleep.holds(
            session_id,
            open_requests,
            Timestamp::now(),
        )
    }

    /// Drain only an idle process, without the ordinary close's background-task
    /// cleanup. Discard the saved relaunch even when the session was already asleep.
    pub(crate) async fn release_for_transfer(
        &self,
        session_id: SessionId,
    ) -> Result<(), DriverError> {
        use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
        let Some(parts) = self.composed_parts() else {
            return Ok(());
        };
        let holds = self.idle_sleep_holds(session_id);
        if holds.open_requests != 0 || holds.is_side_question_running {
            return Err(DriverError::SessionTurnInFlight { session_id });
        }
        if self.session_process_state(session_id) != SessionProcessState::Down
            && self.sleep_session(session_id).await? != SessionSleepState::Asleep
        {
            return Err(DriverError::SessionTurnInFlight { session_id });
        }
        if self.session_process_state(session_id) != SessionProcessState::Down {
            return Err(DriverError::SessionTurnInFlight { session_id });
        }
        parts
            .establishment
            .task_services
            .idle_sleep
            .forget_session(session_id);
        drop(parts.restarts.forget_session(session_id));
        parts
            .establishment
            .inspector_reads
            .forget_session(session_id);
        Ok(())
    }

    /// Stops the session's process for the idle sleep: its input closes, so Claude Code finishes
    /// writing its conversation, and the answer comes once it exited, the binding, conversation,
    /// account, settings and inbox kept. A session with no process the driver started here, such
    /// as one the person runs in their own terminal, is never stopped and answers `Awake`.
    pub(crate) async fn sleep_session(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSleepState, DriverError> {
        let Some(parts) = self.composed_parts() else {
            return Ok(SessionSleepState::Awake);
        };
        let idle_sleep = &parts.establishment.task_services.idle_sleep;
        if idle_sleep.is_asleep(session_id) {
            return Ok(SessionSleepState::Asleep);
        }
        let Some(live) = parts.slots().live_session(session_id) else {
            return Ok(SessionSleepState::Awake);
        };
        let Some((close, resume)) = parts.restarts.begin_sleep(&live) else {
            return Ok(SessionSleepState::Awake);
        };
        // Kept before the stop, so a send arriving while it stops wakes the session after it.
        idle_sleep.keep_for_wake(session_id, resume);
        parts.restarts.finish_sleep(close, &live).await;
        Ok(SessionSleepState::Asleep)
    }

    /// Wakes a sleeping session: its conversation resumes by id on the same account, folder,
    /// settings and level, and the bring-up reads the command list and tool servers again and
    /// measures spend from what the conversation already reported. A session this daemon put to
    /// sleep resumes as it ran; one found asleep after a restart of the daemon resumes from its
    /// stored binding, and stays `Asleep` where every run in progress waits on the person, is
    /// pausing, or stops, so no process is started. A session with a process, or one that never
    /// ran, answers `Awake` at once, once any work on its conversation at rest has ended. Fails
    /// with the resume's failure, the session left asleep.
    pub(crate) async fn wake_session(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSleepState, DriverError> {
        let parts = self.parts()?;
        let idle_sleep = &parts.establishment.task_services.idle_sleep;
        if let Some(resume) = idle_sleep.resume_for_wake(session_id) {
            return parts.restarts.wake(resume).await;
        }
        loop {
            match parts.slots().read_slot(session_id) {
                ClaudeSlotReading::Empty => break,
                // Work at rest, such as a rename, holds the slot with no process coming.
                ClaudeSlotReading::Resting(resting) => {
                    resting.wait().await;
                }
                ClaudeSlotReading::Establishing(_) | ClaudeSlotReading::Process => {
                    return Ok(SessionSleepState::Awake);
                }
            }
        }
        let stored = self
            .sources
            .ports
            .session_resumes
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .read_resume(session_id)
            .await
            .map_err(DriverError::Internal)?;
        let Some(stored) = stored else {
            return Ok(SessionSleepState::Awake);
        };
        parts.restarts.wake(stored).await
    }
}

// Whether `text` names a scheduling tool, so an `assistant` frame naming none is never parsed.
fn mentions_schedule_tool(text: &str) -> bool {
    [
        SCHEDULE_WAKEUP_TOOL,
        CRON_CREATE_TOOL,
        CRON_DELETE_TOOL,
        CRON_LIST_TOOL,
    ]
    .iter()
    .any(|tool_name| text.contains(tool_name))
}

// The scheduling calls an `assistant` frame makes, by their tool-use id.
fn read_schedule_calls(text: &str) -> Vec<(String, PendingScheduleCall)> {
    let Ok(frame) = serde_json::from_str::<ClaudeMessageFrame>(text) else {
        return Vec::new();
    };
    frame
        .tool_uses()
        .filter_map(|(call_id, tool_name, input)| {
            let input = || {
                input
                    .and_then(|input| serde_json::from_str::<ScheduleCallInput>(input.get()).ok())
                    .unwrap_or_default()
            };
            let call = match tool_name {
                SCHEDULE_WAKEUP_TOOL => PendingScheduleCall::Wakeup,
                CRON_CREATE_TOOL => PendingScheduleCall::CronCreate {
                    cron: input().cron?,
                },
                CRON_DELETE_TOOL => PendingScheduleCall::CronDelete {
                    job_id: input().id?,
                },
                CRON_LIST_TOOL => PendingScheduleCall::CronList,
                _ => return None,
            };
            Some((call_id.to_owned(), call))
        })
        .collect()
}

// A job's `recurring`, which Claude Code takes as true where a job leaves it out.
fn read_recurring(recurring: Option<bool>) -> bool {
    recurring.unwrap_or(true)
}

// One job of a `CronList` result; `None` where it is no object or its id or schedule no string.
fn read_listed_job(listed_job: &Value) -> Option<ListedJob<'_>> {
    Some(ListedJob {
        id: listed_job.get("id")?.as_str()?,
        cron: listed_job.get("cron")?.as_str()?,
        is_recurring: read_recurring(listed_job.get("recurring").and_then(Value::as_bool)),
        next_fire_at: read_epoch_milliseconds(listed_job.get("nextFireAt")),
    })
}

// One stored schedule as of `now`, the instant a resume began, as the job a resume restores with
// its stored Claude Code id: a single fire still ahead as a one-shot job, or a row in the
// recurring shape not yet expired, which is a recurring job or a one-shot job whose time Claude
// Code did not state, held alike until a list leaves it out; `None` for a recurring-shaped row
// already expired, a fire already past, or a fire with no id, a wake-up a resume never restores.
fn read_stored_job(schedule: KeptSchedule, now: Timestamp) -> Option<(Option<String>, KeptJob)> {
    match schedule {
        KeptSchedule::Recurring {
            expires_at: Some(expires_at),
            ..
        } if expires_at <= now => None,
        KeptSchedule::Recurring {
            cron,
            next_fire_at,
            expires_at,
            job_id,
        } => Some((
            job_id,
            KeptJob {
                cron,
                is_recurring: true,
                next_fire_at,
                expires_at,
            },
        )),
        KeptSchedule::Once {
            fires_at,
            job_id: Some(job_id),
        } if fires_at > now => Some((
            Some(job_id),
            KeptJob {
                cron: String::new(),
                is_recurring: false,
                next_fire_at: Some(fires_at),
                expires_at: None,
            },
        )),
        KeptSchedule::Once { .. } => None,
    }
}

// When a recurring job made at `made_at` expires, `maxAgeMs` after it as Claude Code reported;
// `None` where its age is absent, `0` (never), under one millisecond, or past the last instant a
// timestamp holds.
fn read_job_expiry(output: &Value, made_at: Timestamp) -> Option<Timestamp> {
    let max_age = read_milliseconds(output.get("maxAgeMs")).filter(|age| *age > 0)?;
    made_at
        .checked_add(SignedDuration::from_millis(max_age))
        .ok()
}

// An epoch-milliseconds member as its instant; `None` when it is no millisecond count or outside
// the range a timestamp holds.
fn read_epoch_milliseconds(member: Option<&Value>) -> Option<Timestamp> {
    Timestamp::from_millisecond(read_milliseconds(member)?).ok()
}

// A millisecond count, any JSON number, a fraction floored to its whole millisecond; `None` when
// absent or not a number.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the milliseconds are whole, and a value past i64 saturates to one jiff refuses"
)]
fn read_milliseconds(member: Option<&Value>) -> Option<i64> {
    Some(member?.as_f64()?.floor() as i64)
}
