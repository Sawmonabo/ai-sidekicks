import { useState } from "react";

import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { WorkspaceListResponse } from "@ai-sidekicks/contracts/repo/workspace";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { NewWorktreeSuggestion } from "@ai-sidekicks/contracts/worktree/lifecycle";

import { BasePicker } from "#renderer/components/BasePicker/BasePicker.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useBranchList } from "#renderer/services/daemon/hooks/useBranchList.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorktreeName } from "../hooks/useWorktreeName.js";

/** One session and the checkout its changes would come from. */
export interface NewWorktreeFormProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly repoMountId: RepoMountId;
  readonly suggestion: NewWorktreeSuggestion;
  readonly sourceBranch: string;
  readonly isSourceDirty: boolean;
  readonly sessionNameOf: (sessionId: string) => string | undefined;
  readonly onCancel: () => void;
  readonly onCreated: () => void;
}

/** Create the branch and folder together, with Git's refusal under the editable part. */
export function NewWorktreeForm(props: NewWorktreeFormProps): React.JSX.Element {
  const { bridge, sessionId, repoMountId, suggestion, sourceBranch, isSourceDirty } = props;
  const [tail, setTail] = useState(suggestion.suggestedTail ?? "");
  const [selected, setBase] = useState<string>();
  const [bringChanges, setBringChanges] = useState(false);
  const [pending, setPending] = useState(false);
  const [revision, refresh] = useState(0);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  type Workspaces = DaemonReply<WorkspaceListResponse>;
  const { value } = useSubjectRead<Workspaces, Workspaces | undefined>(
    bridge,
    JSON.stringify([sessionId, repoMountId]),
    (_key, signal) => callDaemon(bridge, "workspace.list", { sessionId, repoMountId }, { signal }),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  const workspace =
    value?.status === "served"
      ? value.value.workspaces.find((entry) => entry.state !== "archived")
      : undefined;
  const branches = useBranchList(bridge, repoMountId);
  const name = `${suggestion.fixedPart}${tail}${suggestion.fixedAfter}`;
  const check = useWorktreeName(bridge, repoMountId, tail === "" ? undefined : name);
  const base = selected ?? sourceBranch;
  const carries = isSourceDirty && bringChanges;
  const mismatch = carries && base !== sourceBranch;
  const ready = !pending && check.accepted && branches.listing !== undefined && !mismatch;
  return (
    <form
      onKeyDown={(event) => {
        if (event.key !== "Escape" || event.defaultPrevented || event.nativeEvent.isComposing)
          return;
        event.preventDefault();
        event.stopPropagation();
        if (!pending) props.onCancel();
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (workspace === undefined || !ready) return;
        setPending(true);
        setFailure(undefined);
        void callDaemon(bridge, "workspace.executionRoot.prepare", {
          workspaceId: workspace.id,
          branchName: name,
          baseRef: base,
          ...(carries ? { carryUncommitted: true } : {}),
        }).then((reply) => {
          setPending(false);
          if (reply.status === "refused") setFailure(reply.refusal);
          else props.onCreated();
        });
      }}
    >
      <fieldset disabled={pending} className="meridian-composer-worktrees__fields">
        <label className="meridian-composer-worktrees__name">
          <span>{suggestion.fixedPart}</span>
          <input
            className="meridian-form__input meridian-form__input--wire"
            aria-label="Worktree name"
            value={tail}
            onChange={(event) => {
              setFailure(undefined);
              setTail(
                event.target.value
                  .toLowerCase()
                  .replace(/[^a-z0-9._-]/gu, "-")
                  .replace(/^[._-]+/u, "")
                  .slice(0, suggestion.tailLimit),
              );
            }}
          />
          <span>{suggestion.fixedAfter}</span>
        </label>
        <span className="meridian-composer-worktrees__faint">Will be created as {name}.</span>
        <span className="meridian-composer-worktrees__faint">
          {suggestion.folderBefore}
          {tail}
        </span>
        {check.error === undefined ? null : (
          <p className="meridian-composer-worktrees__error">
            {check.error} {check.retry && <TryAgainButton onPress={check.retry} />}
          </p>
        )}
        <BasePicker
          {...branches}
          source={sourceBranch}
          base={base}
          change={(branch) => {
            setBase(branch);
            setFailure(undefined);
          }}
        />
        {isSourceDirty && (
          <label className="meridian-composer-worktrees__carry">
            <input
              type="checkbox"
              checked={bringChanges}
              onChange={(event) => {
                setFailure(undefined);
                setBringChanges(event.target.checked);
              }}
            />
            Bring uncommitted changes
          </label>
        )}
        {mismatch && <span>Choose {sourceBranch} as the base to bring changes over.</span>}
        {value !== undefined && workspace === undefined && (
          <InlineRefusal
            code="workspace-unavailable"
            detail="Couldn't load this session's workspace"
            onTryAgain={() => refresh((current) => current + 1)}
          />
        )}
        {failure !== undefined && (
          <InlineRefusal
            code="worktree-create-refused"
            detail={failureWords(failure, props.sessionNameOf)}
            attempt={failure}
          />
        )}
        <div className="meridian-composer-worktrees__actions">
          <button type="button" className="meridian-clickable-word" onClick={props.onCancel}>
            Cancel
          </button>
          <button
            type="submit"
            className="meridian-action-button meridian-action-button--small meridian-action-button--outline"
            disabled={workspace === undefined || !ready}
          >
            Create and move here
          </button>
        </div>
      </fieldset>
    </form>
  );
}

function failureWords(
  refusal: ExtendedRefusal,
  sessionNameOf: NewWorktreeFormProps["sessionNameOf"],
): string {
  const { code, reason, detail, holder } = refusal;
  if (code === "worktree.branchCollision") return "A worktree already uses this branch.";
  if (code !== "worktree.createFailed") return refusalCause(code, reason, detail);
  if (reason === "carryCheckoutRunning") {
    const running = holder?.sessionId && sessionNameOf(holder.sessionId);
    return `Couldn't bring changes over · ${running ?? "Another session"} is running in this checkout`;
  }
  // The service includes Git's own line, or the command to recover a failed carry.
  return detail;
}
