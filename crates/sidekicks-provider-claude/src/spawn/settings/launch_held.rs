//! The file boundaries and deny rules Claude Code holds from startup.
//! A stricter rule can wait for the process to be idle. A change that
//! could leave too much access must land before the next turn.

use std::sync::Mutex;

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

/// A permission send cannot take back file boundaries or deny rules
/// the process needed at launch to continue an interrupted turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeLaunchHeldRules {
    /// The process's switches can be changed only by a new launch.
    pub(crate) uses_launch_switches: bool,
    /// App switches that removed or excluded these declarations at launch.
    pub(crate) withheld_bindings: Vec<McpServerBindingRef>,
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

/// The process's original rules and any changes waiting for a relaunch.
#[derive(Debug, Default)]
pub(crate) struct ClaudeLaunchHeld {
    rules: ClaudeLaunchHeldRules,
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

// Keep a change visible while any of its original restrictions still applies.
#[derive(Debug)]
struct ClaudeWaitingChange {
    change: SessionWaitingChange,
    denies: Vec<String>,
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
            owed: Mutex::new(owed),
        }
    }

    /// Whether a live toggle could write the person's config or leave a launch exclusion in force.
    pub(crate) fn uses_launch_switches(&self) -> bool {
        self.rules.uses_launch_switches
    }

    /// Whether the app withheld this binding before the process could report it.
    pub(crate) fn withheld(&self, binding: &McpServerBindingRef) -> bool {
        self.rules.withheld_bindings.contains(binding)
    }

    /// A launch deny rule outlasts its revocation. The file tools also keep
    /// their working-directory restriction once a send turns it on. Wait for
    /// an idle process before releasing either restriction.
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
        let mut owed = lock(&self.owed);
        owed.blocks_writes_outside |= permissions
            .block_writes_outside_working_directories
            .is_some();
        let blocks_below_sandboxed =
            owed.blocks_writes_outside && level != Some(PermissionLevel::Sandboxed);
        if !owed.rules.blocks_turn() {
            owed.rules = if !missing.is_empty() || blocks_below_sandboxed {
                RuleRelaunch::AfterBackgroundWork
            } else {
                RuleRelaunch::None
            };
        }
        for waiting in &mut owed.waiting {
            waiting.denies.retain(|deny| missing.contains(&deny));
            waiting.blocks_writes_outside &= blocks_below_sandboxed;
        }
        owed.waiting
            .retain(|waiting| !waiting.denies.is_empty() || waiting.blocks_writes_outside);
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
        let is_block_new = blocks_below_sandboxed
            && !owed
                .waiting
                .iter()
                .any(|waiting| waiting.blocks_writes_outside);
        if new_denies.is_empty() && !is_block_new {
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
            blocks_writes_outside: is_block_new,
        });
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
