//! What a Claude Code process holds from its launch, which no later flag-settings send takes back,
//! the stdio servers it keeps out in place, the file tools it holds to the working directories, and
//! the relaunch it owes the session once the session no longer gives it a held value or keeps
//! stdio servers out in place. Each is as strict as the
//! session's or stricter, so the relaunch waits for a moment with no turn and no background work,
//! and a turn meanwhile goes ahead under it. The changes that left a held value standing wait with
//! it, each as the session record shows it, until the relaunch.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::approval::{ApprovalCategory, RememberedScope};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::session::controls::events::SessionWaitingChange;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::native_helpers::PackAgent;
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_std::mutex_lock::lock;

use crate::session::transport::control::{ClaudePermissionsDocument, ClaudeSandboxSettings};

/// What a process holds from its launch that no later flag-settings send can take back: a later
/// send joins a launch value and never removes it. A process launched at Sandboxed
/// either protects its local servers or excludes them. A continued turn also
/// holds its launch deny rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeLaunchHeldRules {
    /// The process's switches can be changed only by a new launch.
    pub(crate) uses_launch_switches: bool,
    /// App-off user entries removed before launching to leave same-name declarations alone.
    pub(crate) withheld_users: Vec<String>,
    /// Disabled names when the address-only launch successfully read the switches.
    pub(crate) sandbox_switch_offs: Option<Vec<String>>,
    // The address-only fallback when local launches cannot be protected.
    pub(super) keeps_out_stdio_servers: bool,
    // Whether its start's send holds the file tools to the working directories.
    pub(super) blocks_writes_outside: bool,
    // The deny rules given at launch.
    pub(super) deny: Vec<String>,
    // The command sandbox given at launch.
    pub(super) sandbox: Option<ClaudeSandboxSettings>,
}

/// What changed the session's rules, which a held value the change left standing waits as.
pub(crate) enum ClaudeRulesChange<'a> {
    /// The session's level moved.
    LevelMoved,
    /// A rule was revoked, with what the daemon's record says it was about.
    RuleRevoked {
        /// The rule.
        rule: &'a ProviderAskRule,
        /// What it was about.
        category: ApprovalCategory,
    },
    /// The rule an answer made was kept; a rule it replaced waits once that rule's own revoke
    /// comes, which carries what the replaced rule was about.
    RuleKept,
    /// A settings file changed, which moves only the folders the person's settings add and their
    /// allows; no rule of the launch's leaves.
    SettingsChanged,
}

/// Keep the deny even if Claude Code cannot identify the binding behind a name.
pub(crate) type ClaudeHeldPrograms = BTreeMap<String, Option<McpServerBindingRef>>;

/// A live process's launch-held rules, the stdio servers it keeps out in place, whether they owe
/// the session a relaunch now, and the changes that wait for it.
#[derive(Debug, Default)]
pub(crate) struct ClaudeLaunchHeld {
    rules: ClaudeLaunchHeldRules,
    // Each stdio server kept out by a send, by the name Claude Code reports it under; they run on
    // until the relaunch, which keeps them out from its launch.
    // Some(empty) still keeps future local programs out on a plugin reload.
    stdio_servers_kept_out_in_place: Mutex<Option<Arc<ClaudeHeldPrograms>>>,
    owed: Mutex<ClaudeOwedRelaunch>,
}

// A move that could leave the process too permissive must land before the next turn.
// A stricter rule can wait for background work to finish.
#[derive(Debug, Default, PartialEq, Eq)]
enum RuleRelaunch {
    #[default]
    None,
    AfterBackgroundWork,
    BeforeNextTurn,
    // The replacement task already owns the restart. This process remains unsafe.
    Replacing,
}

impl RuleRelaunch {
    fn blocks_turn(&self) -> bool {
        matches!(self, Self::BeforeNextTurn | Self::Replacing)
    }
}

#[derive(Debug, Default)]
struct ClaudeOwedRelaunch {
    rules: RuleRelaunch,
    // The latest saved definitions for the next spawn, only while they differ from this one's.
    next_agents: Option<Vec<PackAgent>>,
    next_policy: Option<SubagentPolicy>,
    is_agent_refresh_owed: bool,
    blocks_writes_outside: bool,
    waiting: Vec<ClaudeWaitingChange>,
}

impl ClaudeOwedRelaunch {
    fn waiting_for_programs(&self) -> bool {
        !self.rules.blocks_turn() && self.waiting.iter().any(|item| item.waits_for_programs)
    }
}

// One change that waits, with the held values it left standing: deny rules the session no longer
// gives, a change in local program protection, or the launch hold on file tools.
#[derive(Debug)]
struct ClaudeWaitingChange {
    change: SessionWaitingChange,
    denies: Vec<String>,
    waits_for_programs: bool,
    blocks_writes_outside: bool,
}

impl ClaudeLaunchHeld {
    /// A process holding `rules` from its launch, owing nothing yet.
    pub(crate) fn new(rules: ClaudeLaunchHeldRules) -> Self {
        let owed = ClaudeOwedRelaunch {
            blocks_writes_outside: rules.blocks_writes_outside,
            ..ClaudeOwedRelaunch::default()
        };
        Self {
            rules,
            stdio_servers_kept_out_in_place: Mutex::default(),
            owed: Mutex::new(owed),
        }
    }

    /// Whether a live toggle could write the person's config or leave a launch exclusion in force.
    pub(crate) fn uses_launch_switches(&self) -> bool {
        self.rules.uses_launch_switches
    }

    /// User declarations left off the command line for this process.
    pub(crate) fn withheld_users(&self) -> &[String] {
        &self.rules.withheld_users
    }

    /// Whether the process keeps every stdio server out from its launch.
    pub(crate) fn keeps_out_stdio_servers_at_launch(&self) -> bool {
        self.rules.keeps_out_stdio_servers
    }

    /// Only a sandboxed launch with its own protected entry can keep local programs.
    pub(crate) fn protects_programs(&self) -> bool {
        self.holds_sandbox() && !self.keeps_out_stdio_servers_at_launch()
    }

    /// Disabled at the address-only launch, absent without a successful read.
    pub(crate) fn sandbox_switch_offs(&self) -> Option<&[String]> {
        self.rules.sandbox_switch_offs.as_deref()
    }

    /// Covers later server discovery even if the in-place move found no programs.
    pub(crate) fn excludes_programs(&self) -> bool {
        self.keeps_out_stdio_servers_at_launch()
            || lock(&self.stdio_servers_kept_out_in_place).is_some()
    }

    /// The original program bindings at a live move onto Sandboxed.
    pub(crate) fn held_programs(&self) -> Option<Arc<ClaudeHeldPrograms>> {
        lock(&self.stdio_servers_kept_out_in_place).clone()
    }

    /// The stdio servers the process keeps out in place, by the names Claude Code reports.
    pub(crate) fn stdio_servers_kept_out_in_place(&self) -> Vec<String> {
        self.held_programs()
            .iter()
            .flat_map(|programs| programs.keys().cloned())
            .collect()
    }

    /// Records `servers` as the stdio servers the process keeps out in place, once the send that
    /// keeps them out, or lets them in again on removal, has gone.
    pub(crate) fn set_stdio_servers_kept_out_in_place(&self, servers: Option<ClaudeHeldPrograms>) {
        *lock(&self.stdio_servers_kept_out_in_place) = servers.map(Arc::new);
    }

    /// Records whether a relaunch is owed once `change` made the session's rules `permissions`
    /// at `level`, sent to the process: owed while the process holds a deny rule the session no
    /// longer gives, keeps out the stdio servers from its launch below Sandboxed, holds the file
    /// tools to the working directories below Sandboxed, which a send carrying that hold starts
    /// and no send lifts, or keeps any server out in place, whose processes only a relaunch ends.
    /// A protected launch keeps its stricter sandbox until idle. An ordinary one
    /// cannot adopt the protected entry in place, even with an empty inventory.
    pub(crate) fn record_owed(
        &self,
        permissions: &ClaudePermissionsDocument,
        level: Option<PermissionLevel>,
        change: &ClaudeRulesChange<'_>,
    ) {
        let rules = &self.rules;
        let missing: Vec<&String> = rules
            .deny
            .iter()
            .filter(|rule| !permissions.deny.contains(rule))
            .collect();
        let waits_for_programs = self.held_programs().is_some()
            || (self.keeps_out_stdio_servers_at_launch() || self.protects_programs())
                && level != Some(PermissionLevel::Sandboxed);
        let mut owed = lock(&self.owed);
        owed.blocks_writes_outside |= permissions
            .block_writes_outside_working_directories
            .is_some();
        let blocks_below_sandboxed =
            owed.blocks_writes_outside && level != Some(PermissionLevel::Sandboxed);
        if !owed.rules.blocks_turn() {
            owed.rules = if !missing.is_empty() || waits_for_programs || blocks_below_sandboxed {
                RuleRelaunch::AfterBackgroundWork
            } else {
                RuleRelaunch::None
            };
        }
        for waiting in &mut owed.waiting {
            waiting.denies.retain(|deny| missing.contains(&deny));
            waiting.waits_for_programs &= waits_for_programs;
            waiting.blocks_writes_outside &= blocks_below_sandboxed;
        }
        owed.waiting.retain(|waiting| {
            !waiting.denies.is_empty()
                || waiting.waits_for_programs
                || waiting.blocks_writes_outside
        });
        let new_denies: Vec<String> = missing
            .into_iter()
            .filter(|deny| {
                !owed
                    .waiting
                    .iter()
                    .any(|waiting| waiting.denies.contains(deny))
            })
            .cloned()
            .collect();
        let is_program_wait_new = waits_for_programs
            && !owed
                .waiting
                .iter()
                .any(|waiting| waiting.waits_for_programs);
        let is_block_new = blocks_below_sandboxed
            && !owed
                .waiting
                .iter()
                .any(|waiting| waiting.blocks_writes_outside);
        if new_denies.is_empty() && !is_program_wait_new && !is_block_new {
            return;
        }
        let since = WireInstant::now();
        let change = match change {
            ClaudeRulesChange::LevelMoved => {
                // Every value a move leaves waits as the one level move, since the first.
                if let Some(moved) = owed.waiting.iter_mut().find(|waiting| {
                    matches!(waiting.change, SessionWaitingChange::LevelMoved { .. })
                }) {
                    moved.denies.extend(new_denies);
                    moved.waits_for_programs |= is_program_wait_new;
                    moved.blocks_writes_outside |= is_block_new;
                    return;
                }
                SessionWaitingChange::LevelMoved { since }
            }
            ClaudeRulesChange::RuleRevoked { rule, category } => {
                SessionWaitingChange::RuleRevoked {
                    category: *category,
                    scope: RememberedScope {
                        kind: rule.kind,
                        pattern: NonEmptyText::new(rule.subject.clone())
                            .expect("a stored rule's words are never empty"),
                        sense: rule.sense,
                    },
                    since,
                }
            }
            // Left standing until the replaced rule's revoke says what it was about.
            ClaudeRulesChange::RuleKept | ClaudeRulesChange::SettingsChanged => return,
        };
        owed.waiting.push(ClaudeWaitingChange {
            change,
            denies: new_denies,
            waits_for_programs: is_program_wait_new,
            blocks_writes_outside: is_block_new,
        });
    }

    /// An in-place change must wait for idle even if work began during the
    /// writer check. A mandatory retirement takes priority.
    pub(crate) fn waiting_for_programs(&self) -> bool {
        lock(&self.owed).waiting_for_programs()
    }

    /// Keep the pending level change until the next opportunity to take it.
    pub(crate) fn defer_program_relaunch(&self) {
        let mut owed = lock(&self.owed);
        if owed.waiting_for_programs() {
            owed.rules = RuleRelaunch::AfterBackgroundWork;
        }
    }

    /// A frame can start or finish the work holding up a pending change.
    pub(crate) fn has_pending_changes(&self) -> bool {
        !lock(&self.owed).waiting.is_empty()
    }

    /// Only a relaunch held up by background work needs an explanation on the changed rows.
    pub(crate) fn changed_waiting_list(
        &self,
        shown: &[SessionWaitingChange],
        has_background_work: impl FnOnce() -> bool,
    ) -> Option<Vec<SessionWaitingChange>> {
        let owed = lock(&self.owed);
        if owed.rules != RuleRelaunch::AfterBackgroundWork
            || owed.waiting.is_empty()
            || !has_background_work()
        {
            return (!shown.is_empty()).then(Vec::new);
        }
        let changes = owed.waiting.iter().map(|waiting| &waiting.change);
        (!changes.clone().eq(shown)).then(|| changes.cloned().collect())
    }

    /// Whether the process holds a command sandbox from its launch, which only a send that turns
    /// the sandbox off takes away.
    pub(crate) fn holds_sandbox(&self) -> bool {
        self.rules.sandbox.is_some()
    }

    /// Replaces a process whose permissions or server switches can no longer match the session
    /// in place, before it accepts another turn even if background work is still running.
    pub(crate) fn require_relaunch_before_next_turn(&self) {
        let mut owed = lock(&self.owed);
        if !owed.rules.blocks_turn() {
            owed.rules = RuleRelaunch::BeforeNextTurn;
        }
    }

    /// A mandatory restart fences the old process even after the restart task takes it.
    pub(crate) fn requires_relaunch_before_next_turn(&self) -> bool {
        lock(&self.owed).rules.blocks_turn()
    }

    /// Replaces a pending pack, dropping the need to relaunch if the last edit was undone.
    pub(crate) fn update_agents(
        &self,
        active: &[PackAgent],
        agents: Vec<PackAgent>,
        active_policy: Option<&SubagentPolicy>,
        next_policy: Option<SubagentPolicy>,
    ) -> bool {
        let mut owed = lock(&self.owed);
        if owed.next_agents.as_deref().unwrap_or(active) == agents
            && owed.next_policy.as_ref().or(active_policy) == next_policy.as_ref()
        {
            return false;
        }
        owed.next_agents = (active != agents).then_some(agents);
        owed.next_policy = next_policy.filter(|policy| Some(policy) != active_policy);
        owed.is_agent_refresh_owed = owed.next_agents.is_some() || owed.next_policy.is_some();
        true
    }

    /// Keeps the active limits and picks up changed native definitions at the next relaunch.
    pub(crate) fn next_subagent_policy(
        &self,
        active: Option<&SubagentPolicy>,
    ) -> Option<SubagentPolicy> {
        lock(&self.owed).next_policy.as_ref().or(active).cloned()
    }

    /// The latest agent list for any relaunch, including a change of account or build.
    pub(crate) fn next_agent_pack(&self, active: &[PackAgent]) -> Vec<PackAgent> {
        lock(&self.owed)
            .next_agents
            .as_deref()
            .unwrap_or(active)
            .to_vec()
    }

    /// Takes the owed relaunch where it is due: never while `is_turn_held` answers `true`, and
    /// while `has_background_work` does only where it is owed before the next turn. Each is asked
    /// only while a relaunch is owed. Answers whether it was taken; one not taken stays owed.
    pub(crate) fn take_due(
        &self,
        is_turn_held: impl FnOnce() -> bool,
        has_background_work: impl FnOnce() -> bool,
    ) -> bool {
        let mut owed = lock(&self.owed);
        let is_due = owed.rules != RuleRelaunch::Replacing
            && (owed.rules != RuleRelaunch::None || owed.is_agent_refresh_owed)
            && !is_turn_held()
            && (owed.rules == RuleRelaunch::BeforeNextTurn || !has_background_work());
        if is_due {
            owed.rules = if owed.rules.blocks_turn() {
                RuleRelaunch::Replacing
            } else {
                RuleRelaunch::None
            };
            owed.is_agent_refresh_owed = false;
        }
        is_due
    }
}
