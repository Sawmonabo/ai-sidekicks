# Provider Notice Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

Each kind of `session.notice.posted`, a notice the daemon records on a session about its provider, the place the provider runs or the session's worktree folder. The driver interface they come through is in [Provider Driver Payload Contracts](./provider-driver-payloads.md).

**A provider's warnings draw no flow row.** The Codex driver maps Codex's warnings and deprecations onto the first shape below, the Claude Code driver maps Claude Code's `system` message of subtype `informational` at level `warning`, such as the one it sends when auto mode at `Reviewed` falls back to billed classifier requests, onto it with `source: 'warning'`, and the daemon maps onto it too a provider's refusal to continue a lead its restart held and a provider's refusal of the settings a new session's starting level is read from; it is no row in the flow. The names and their categories are [Spec-005](../../specs/005-session-event-taxonomy-and-audit-log.md)'s.

```ts
// session.notice.posted of kind `providerWarning` (Spec-005 §Session Lifecycle): Codex's `warning`,
// whose `message` becomes `text`, or its `deprecationNotice`, whose `summary` becomes `text` and
// whose `details` are kept beside it; Claude Code's `system` message of subtype `informational` at
// level `warning`, such as the one it sends when auto mode at `Reviewed` falls back to billed
// classifier requests, its words as `text` with `source: "warning"`; a provider's refusal to
// continue a lead the daemon's restart held once its answers were given, its words as `text` where
// it gave any and posted without `text` where it gave none; or a provider's refusal of the settings
// a new session's starting level is read from, which starts the session at `Read-only`, its words
// as `text` with `source: "warning"`, recorded once in the write of its `session.activated`.
// Recorded so the working line's warnings count and its list survive a reload; it draws no flow
// row. `configWarning` and `guardianWarning` are not this kind, nor is the `warning` right after
// `model/rerouted` in the same turn, which is that switch's `sentence`.
interface SessionNoticeProviderWarning {
  sessionId: SessionId;
  kind: "providerWarning";
  source: "warning" | "deprecation" | "refusal";
  text?: string; // the provider's own words; absent only on a refusal it gave none for
  details?: string; // a deprecation's details; absent on a warning
}

// session.notice.posted of kind `levelUnavailable`: a level the session cannot run here. Either an
// account switch moved the session onto an account that cannot run the level it was at, so it runs
// at `Ask`, or the provider reported running `Sandboxed` where its sandbox cannot start here, so the
// level moves and its commands fail rather than run unsandboxed. One flow row naming the level, such
// as `Reviewed isn't available on this Claude Code account`.
interface SessionNoticeLevelUnavailable {
  sessionId: SessionId;
  kind: "levelUnavailable";
  level: PermissionLevel; // the level that cannot run
}

// session.notice.posted of kind `levelMoved`: the session's level or mode moved, by the person or by
// a mode its provider reported running, whether a process was open or not. It carries both as they
// now stand, so every client's level and mode controls read one source, and draws no row.
interface SessionNoticeLevelMoved {
  sessionId: SessionId;
  kind: "levelMoved";
  level: PermissionLevel;
  sessionMode: SessionMode;
}

// session.notice.posted of kind `providerUpdated`: the session moved to the provider's new build,
// its process or service replaced and its conversation resumed when its running reply ended, or at
// once while it was idle. It draws the faint line `<Provider> updated · <old version> → <new
// version> · What's new` above the composer until the next message is sent, and no flow row.
interface SessionNoticeProviderUpdated {
  sessionId: SessionId;
  kind: "providerUpdated";
  provider: ProviderId;
  fromVersion: string; // as the provider reports it
  toVersion: string;
}

// session.notice.posted of kind `settingsIgnored`: the provider started without part of its own
// settings, read from the provider's own report and quoted, never composed (Spec-005 §Session
// Lifecycle). It splits by the shape of that report, never by provider: a report naming a file and
// a line, both always (Codex's `Invalid configuration; using defaults`), or one naming a file and a
// key, each only where known (the `Invalid settings` block `claude doctor` prints, which names no
// line). It names the agent whose provider process reported it, so the line is drawn in that
// agent's transcript: the lead's for the session's own provider. It is a row of the conversation and
// never stands; each new start's reading posts each one it still finds, and a Codex reconnect that
// started no new process posts none again.
type SessionNoticeSettingsIgnored = {
  sessionId: SessionId;
  kind: "settingsIgnored";
  provider: ProviderId;
  agentId: AgentId;
} & ({ file: string; line: number; key?: never } | { file?: string; key?: string; line?: never });

// A provider process that ends on its own is restarted by the daemon: at once, then after 1 s, 2 s,
// 4 s and so on, the working line reading `Reconnecting…` meanwhile. A crash during a turn ends that
// turn as the run's failed row (`agent.run.failed`'s `processExit`, beside its `provider`), and the
// restart that brings the process back posts `providerRestarted` on that session; a crash while idle
// shows nothing. A Codex service the
// daemon started that stays alive but answers nothing for 2 minutes is ended by the daemon and
// restarted the same way as a crash, the turn it cut reading `Turn ended · Codex stopped
// answering · no reply for 2 minutes`; a service the daemon only joined is never ended.

// session.notice.posted of kind `providerCrashLoop`: the provider process crashed for the fifth
// time within three minutes, or a Codex service the daemon ended for its silence was ended so for
// the fifth time within thirty minutes, and the daemon stopped restarting it. It is drawn as a row
// of the conversation, never a banner, and nothing ends it: the session's next send starts the
// provider again before it writes its message, through the same restart `session.restart` takes,
// and is refused `provider.process.ended` when that start's process ends again. It carries exactly
// one of the exit code, the signal, the seconds the service answered nothing and the start's
// failure the daemon observed, the first three as `agent.run.failed`'s `processExit` does, or
// `isEndUnread` where no wait could read how its last process ended and no restart failed, so no
// other cause is known; that row names the provider with no cause.
type SessionNoticeProviderCrashLoop = {
  sessionId: SessionId;
  kind: "providerCrashLoop";
  provider: ProviderId;
} & (
  | {
      exitCode: number;
      signal?: never;
      silentSeconds?: never;
      startFailure?: never;
      isEndUnread?: never;
    }
  | {
      signal: string;
      exitCode?: never;
      silentSeconds?: never;
      startFailure?: never;
      isEndUnread?: never;
    }
  | {
      silentSeconds: number;
      exitCode?: never;
      signal?: never;
      startFailure?: never;
      isEndUnread?: never;
    }
  | {
      startFailure: string;
      exitCode?: never;
      signal?: never;
      silentSeconds?: never;
      isEndUnread?: never;
    }
  | {
      isEndUnread: true;
      exitCode?: never;
      signal?: never;
      silentSeconds?: never;
      startFailure?: never;
    }
);

// session.notice.posted of kind `providerRestarted`: a provider process a crash ended the session's
// running turn on, or its crash loop stopped, runs again, brought back by the daemon's own restart,
// the next send's start or `session.restart`. Posted once on each such session (on a shared Codex
// service its idle sessions stay quiet) and drawn as a row; it ends nothing.
type SessionNoticeProviderRestarted = {
  sessionId: SessionId;
  kind: "providerRestarted";
  provider: ProviderId;
};

// session.notice.posted of kind `providerMissing`: the session's provider is not installed where
// the session runs, so no provider process started (Spec-001 §Fallback Behavior). One flow row
// naming the provider, opening Settings › Providers on its section. `place` is present on a Windows
// computer with a WSL 2 distribution and names where the session runs; the row then reads `Claude
// Code is not installed in Ubuntu.` with `Install in Ubuntu`, which opens that provider's `Ubuntu
// (WSL)` row, or, for a Windows folder, `Claude Code is not installed on Windows.` with `Install on
// Windows`, which opens that provider's `Windows` row. A stored session whose provider has no
// registered driver lands the same row with no section to open, its row reading `<Provider> isn't
// available in this version of the app. The transcript stays readable.`, and its stored transcript
// still reads.
interface SessionNoticeProviderMissing {
  sessionId: SessionId;
  kind: "providerMissing";
  provider: ProviderId;
  place?: Place;
}

// session.notice.posted of kind `distributionRemoved`: the WSL 2 distribution the session runs in
// is no longer on this computer (`wsl --unregister`, a reset, or WSL uninstalled). One flow row,
// `Ubuntu is no longer on this computer, so this session cannot run.`; the store and the transcript
// are untouched.
interface SessionNoticeDistributionRemoved {
  sessionId: SessionId;
  kind: "distributionRemoved";
  distro: string; // as `wsl -l` prints it
}

// session.notice.posted of kind `wslNotAnswering`: two `wsl.exe` runs missed their deadlines with
// no success between them, so the daemon starts no more until the next wake or the hour. One flow
// row on every session in any distribution, `WSL is not answering. Restarting Windows brings it
// back.`; Windows sessions get none.
interface SessionNoticeWslNotAnswering {
  sessionId: SessionId;
  kind: "wslNotAnswering";
}

// session.notice.posted of kind `distributionRestartFailed`: the WSL server for the session's
// distribution failed its fifth restart. One flow row,
// `Ubuntu stopped and could not start again. Restarting Windows usually brings it back.`, with
// `error` under it word for word where the last start gave one.
interface SessionNoticeDistributionRestartFailed {
  sessionId: SessionId;
  kind: "distributionRestartFailed";
  distro: string; // as `wsl -l` prints it
  // what the last start gave, word for word; absent where it printed nothing before its deadline
  error?: string;
}

// session.notice.posted of kind `fastOutputUnavailable`: the provider says fast output is not on
// for a turn that asked for it. One flow row, its words held by Spec-021 §Session Composer.
interface SessionNoticeFastOutputUnavailable {
  sessionId: SessionId;
  kind: "fastOutputUnavailable";
  runId: RunId; // the run whose turn asked for fast output
  reason?: string; // the provider's own words, absent when it sent none
}

// session.notice.posted of kind `steeredWordsBlocked`: the person's own prompt hook blocked words
// the app steered into a turn for the person, never sent as a message of theirs: the note steered
// into a waiting turn when the person moved its helpers to the background, or the reason or
// correction steered after the person declined an approval; with the hook's own answer. One line
// at the end of the turn that took them, `Blocked by hook · <words>`, or `Blocked by hook` alone (Spec-011
// §Required Behavior); the provider keeps no record of the block itself.
interface SessionNoticeSteeredWordsBlocked {
  sessionId: SessionId;
  kind: "steeredWordsBlocked";
  runId: RunId; // the run whose turn took the steered words
  words?: string; // the hook's own answer as the provider reports it, absent when it gave none
}

// A move or re-attach that leaves the old undo points behind writes one session.notice.posted
// on each session in that project. New undo points start with the new folder.
interface SessionNoticeCapturesLeftBehind {
  sessionId: SessionId;
  kind: "capturesLeftBehind";
  path: string; // the previous project root, for example ~/work/old after shortening for display
}

// session.notice.posted of kind `worktreeRebuilt`: a run's setup rebuilt the session's own worktree
// folder, deleted outside the app, from its branch at the same place before the run started
// (Spec-008 §Fallback Behavior). One quiet row at the message that started the run,
// `Worktree rebuilt from <branch>`.
interface SessionNoticeWorktreeRebuilt {
  sessionId: SessionId;
  kind: "worktreeRebuilt";
  branch: string; // the branch the tree was added again on, as git names it
}

// One quiet row in the run after a sandboxed command in a linked worktree.
// The operation appeared during the command. Its source is unknown.
interface SessionNoticeMainCheckoutOperationAppeared {
  sessionId: SessionId;
  kind: "mainCheckoutOperationAppeared";
  runId: RunId;
  operation: "merge" | "rebase" | "bisect" | "cherryPick" | "revert";
}
```
