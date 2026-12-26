import type {
  CommandApprovalSettings,
  GitApprovalSettings,
} from "@ai-sidekicks/contracts/machine/settings";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";
import type { SettingsControl } from "../../types.js";
import { voiceControlId } from "#renderer/routing/readers.js";

type YoloApproval = Exclude<keyof CommandApprovalSettings, "git" | "sharedShell">;

interface ApprovalSwitch<Member extends string> extends SettingsControl {
  readonly member: Member;
}

/** The provider settings that can be reached from an active conversation. */
export const VOICE_CONTROLS: Readonly<Record<VoiceKind, SettingsControl>> = {
  dictation: { id: voiceControlId("dictation"), label: "Dictation language" },
  call: { id: voiceControlId("call"), label: "Speaking voice" },
};

/** These machine settings appear once even when there are no saved accounts. */
export const ACCOUNT_MAINTENANCE = {
  fresh: {
    id: "keep-accounts-fresh",
    label: "Keep accounts fresh",
    hint: "Checks limits every five minutes for all eligible accounts, even when you’re not using them. Providers can renew supported sign-ins during a check.",
  },
  start: {
    id: "start-usage-windows",
    label: "Start usage windows automatically",
    hint: "Starting a window sends a short message on a low-cost model. It counts toward that account’s usage and spend.",
  },
  wake: {
    id: "wake-for-window-start",
    label: "Wake this computer for it",
    hint: "If a window resets while this computer sleeps, it starts at the reset instead of waiting until the next wake.",
  },
} satisfies Record<string, SettingsControl>;

/** The controls apply to every provider on this machine. */
export const COMMAND_APPROVALS: SettingsControl = {
  id: "command-approvals",
  label: "Command approvals",
  hint: "Choose which Git and shared terminal commands need approval.",
};

/** How sidekicks can use terminals shared with the person. */
export const SHARED_SHELL_CONTROL: SettingsControl = {
  id: "shared-terminals",
  heading: COMMAND_APPROVALS.label,
  label: "Shared terminals for sidekicks",
  hint: "Sandboxed runs stay inside the sandbox without prompts.",
};

/** The section heading shared by the switches and their search results. */
export const YOLO_APPROVAL_HEADING = "YOLO approvals";

/** Extra confirmations for commands the app runs at YOLO. */
export const YOLO_APPROVAL_CONTROLS: readonly ApprovalSwitch<YoloApproval>[] =
  approvalSwitches<YoloApproval>(YOLO_APPROVAL_HEADING, {
    yoloConfirmRemovals: {
      label: "Ask before deleting files",
      hint: "Covers direct removal commands such as rm and find -delete in shared terminals.",
    },
    yoloConfirmUnknown: {
      label: "Ask about unknown commands",
      hint: "Covers shared terminal commands the app can't fully read or identify.",
    },
    yoloConfirmGit: {
      label: "Ask about selected Git commands",
      hint: "Covers shared terminals and workflow commands at YOLO.",
    },
  });

/** The heading for the Git operations that can require one-time approval. */
export const GIT_APPROVAL_HEADING = "One-time Git approvals";

/** A switch per operation, in the same order on the page and in search. */
export const GIT_APPROVAL_CONTROLS: readonly ApprovalSwitch<keyof GitApprovalSettings>[] =
  approvalSwitches<keyof GitApprovalSettings>(GIT_APPROVAL_HEADING, {
    push: {
      label: "Ask before force pushes or remote deletions",
      hint: "git push --force, --force-with-lease or --delete",
    },
    branch: {
      label: "Ask before forcing a branch deletion",
      hint: "git branch -D",
    },
    reset: {
      label: "Ask before a hard reset",
      hint: "git reset --hard",
    },
    checkout: {
      label: "Ask before forcing a checkout or replacing files",
      hint: "git checkout --force or git checkout -- <path>",
    },
    switch: {
      label: "Ask before forcing a branch switch",
      hint: "git switch --force",
    },
    restore: {
      label: "Ask before restoring worktree files",
      hint: "git restore <path> or git restore --worktree <path>",
    },
    clean: {
      label: "Ask before deleting untracked files",
      hint: "git clean -f",
    },
    stash: {
      label: "Ask before deleting stashes",
      hint: "git stash drop or git stash clear",
    },
    worktree: {
      label: "Ask before forcing a worktree removal",
      hint: "git worktree remove --force",
    },
    reflog: {
      label: "Ask before deleting or expiring reflog entries",
      hint: "git reflog delete or git reflog expire",
    },
    gc: {
      label: "Ask before pruning immediately during garbage collection",
      hint: "git gc --prune=now",
    },
    prune: {
      label: "Ask before pruning unreachable objects",
      hint: "git prune",
    },
    updateRef: {
      label: "Ask before deleting a Git reference",
      hint: "git update-ref -d",
    },
    rebase: {
      label: "Ask before rebasing commits",
      hint: "git rebase",
    },
    amend: {
      label: "Ask before amending the last commit",
      hint: "git commit --amend",
    },
  });

/** Restores only the command approval preferences. */
export const RESET_APPROVALS: SettingsControl = {
  id: "reset-command-approvals",
  heading: COMMAND_APPROVALS.label,
  label: "Reset command approvals to defaults",
};

function approvalSwitches<Member extends string>(
  heading: string,
  words: Readonly<Record<Member, { label: string; hint: string }>>,
): readonly ApprovalSwitch<Member>[] {
  return (Object.keys(words) as Member[]).map((member) => ({
    id: `approval-${member}`,
    heading,
    member,
    ...words[member],
  }));
}
