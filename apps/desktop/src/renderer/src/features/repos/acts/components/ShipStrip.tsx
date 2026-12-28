import "./ShipStrip.css";
import { useCallback, useState } from "react";
import type {
  GitActionPreviewRequest,
  GitBranchContextReadResponse,
} from "@ai-sidekicks/contracts/git/local";
import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { requestLabel, requestWords } from "#renderer/lib/change-request.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ShipFormAction } from "../hooks/useShipDraft.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { useBranchContext } from "#renderer/services/daemon/session/hooks/useBranchContext.js";
import { usePreview, useShipAction } from "../hooks/useShipAction.js";
import { ShipForm } from "./ShipForm.js";

interface ShipStripProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly session: SessionStore;
  readonly worktreeName: string | undefined;
  readonly isLive: boolean;
  readonly repoMountId: RepoMountId;
  readonly branch: ReturnType<typeof useBranchContext>;
}

type Action = GitActionPreviewRequest["act"];
type Progress = ReturnType<typeof useShipAction>;
const WAIT_REASON = "Wait for the run to finish";

/** Only offer actions on a successfully read Git checkout. */
export function ShipStrip({
  bridge,
  sessionId,
  session,
  worktreeName,
  repoMountId,
  isLive,
  branch: { read, state },
}: ShipStripProps): React.JSX.Element {
  const clock = useClock();
  const [commitHead, setCommitHead] = useState<string>();
  const [proposal, setProposal] = useState<{
    head: string;
    host: NonNullable<GitBranchContextReadResponse["hostKind"]>;
  }>();
  const [held, setHeld] = useState<{ value: GitBranchContextReadResponse; completed: boolean }>();
  const refresh = useCallback(
    (completed?: Action) => {
      if (completed) {
        if (completed === "commit") setCommitHead(undefined);
        if (completed === "openChangeRequest") setProposal(undefined);
        if (read?.state.kind === "loaded") setHeld({ value: read.state.value, completed: true });
      }
      read?.refresh("user-request");
    },
    [read],
  );
  const progress = useShipAction(bridge, sessionId, refresh);
  // A disconnect keeps the last facts on screen. A completed command needs fresh facts to act.
  const context = state.kind === "loaded" ? state.value : held?.value;
  if (context !== undefined && context !== held?.value) {
    setHeld({ value: context, completed: false });
  }
  const failure = state.kind === "failed" && state.refusal.code !== CONNECTION_UNAVAILABLE_CODE && (
    <div className="meridian-ship__line">
      Couldn't load git status
      {state.retryStanding !== "retrying" && <TryAgainButton onPress={() => refresh()} />}
    </div>
  );
  if (context === undefined)
    return failure ? (
      <div className="meridian-ship">{failure}</div>
    ) : (
      <LoadingNotice clock={clock} placement="block" title="Loading…" />
    );
  const isCurrent = state.kind === "loaded" && held?.completed !== true;
  const waitReason = isLive ? WAIT_REASON : undefined;
  const { headBranch, hostKind } = context;
  const host = requestWords(hostKind ?? proposal?.host);
  const requestName = host.name.toLowerCase();
  const { primary, alternate, sentence } = branchActions(context, requestName);
  const offered = (act: Action) => act === primary || act === alternate;
  const committing = commitHead === headBranch && offered("commit");
  if (commitHead && !committing) setCommitHead(undefined);

  // A local-only response during host backoff says nothing about an open proposal.
  // Keep its editors mounted through local actions, never across a branch or host switch.
  const drafting = proposal?.head === headBranch && (!hostKind || proposal.host === hostKind);
  if (proposal && !drafting) setProposal(undefined);
  const canOpen = offered("openChangeRequest");
  const labels = {
    commit: "Commit",
    push: "Push",
    pull: "Pull",
    openChangeRequest: "Open " + requestName,
  };
  const startForm = (act: ShipFormAction) => {
    progress.close();
    if (act === "commit") setCommitHead(headBranch);
    else if (hostKind) setProposal({ head: headBranch, host: hostKind });
  };
  const actionButton = (
    act: Action,
    isPrimary: boolean,
    values?: GitActionPreviewRequest,
    confirmed?: () => void,
  ) => (
    <ShipButton
      key={act}
      bridge={bridge}
      context={context}
      label={labels[act]}
      isPrimary={isPrimary}
      isCurrent={isCurrent && (act !== "openChangeRequest" || canOpen)}
      waitReason={waitReason}
      progress={progress}
      confirmed={confirmed}
      request={act === "push" || act === "pull" ? { act, sessionId } : values}
      open={
        (act === "commit" && !committing) || (act === "openChangeRequest" && !drafting)
          ? () => startForm(act)
          : undefined
      }
    />
  );
  const form = (act: ShipFormAction) => (
    <ShipForm
      key={JSON.stringify([headBranch, act, act === "commit" ? undefined : proposal?.host])}
      session={session}
      worktreeName={worktreeName}
      host={act === "commit" ? undefined : proposal?.host}
      bridge={bridge}
      sessionId={sessionId}
      repoMountId={repoMountId}
      context={context}
      act={act}
      hidden={progress.active || Boolean(failure) || (act === "openChangeRequest" && committing)}
      isCurrent={isCurrent}
      waitReason={waitReason}
      submit={(request, confirmed) => actionButton(act, true, request, confirmed)}
      cancel={() => {
        progress.close();
        if (act === "commit") setCommitHead(undefined);
        else setProposal(undefined);
      }}
    />
  );
  return (
    <section className="meridian-ship" aria-label="Git actions">
      {failure || (
        <div className="meridian-ship__line">
          <code>{context.headBranch}</code>
          <span>{sentence}</span>
        </div>
      )}
      {drafting && !hostKind && isCurrent && !committing && (
        <div className="meridian-ship__line">
          <AnnouncedLine
            element="span"
            politeness="assertive"
            words={"Couldn't check " + host.service}
          />
          <TryAgainButton onPress={() => refresh()} />
        </div>
      )}
      {drafting && form("openChangeRequest")}
      {committing && form("commit")}
      {!committing && (!drafting || !canOpen) && !progress.active && !failure && (
        <div className="meridian-ship__buttons">
          {primary !== undefined && actionButton(primary, true)}
          {alternate !== undefined && actionButton(alternate, false)}
        </div>
      )}
      {progress.active && (
        <Commands
          progress={progress}
          isCurrent={isCurrent && (progress.act !== "openChangeRequest" || (drafting && canOpen))}
          waitReason={waitReason}
        />
      )}
      {progress.error !== undefined && (
        <div className="meridian-ship__line">
          {progress.error}
          <TryAgainButton
            onPress={() => {
              progress.close();
              refresh();
            }}
          />
        </div>
      )}
    </section>
  );
}

function branchActions(
  context: GitBranchContextReadResponse,
  request: string,
): {
  readonly primary?: Action;
  readonly alternate?: Action;
  readonly sentence: string;
} {
  const {
    pendingOperation,
    headBranch,
    baseBranch,
    aheadOfBase,
    behindBase,
    uncommittedFileCount,
    hasRemote,
    unpushedCommitCount,
    hostKind,
  } = context;
  if (pendingOperation !== undefined)
    return {
      sentence: `A ${pendingOperation.kind} is in progress — run ${pendingOperation.endCommand} in the terminal.`,
    };
  if (headBranch === "HEAD")
    return { sentence: "Detached HEAD · switch branches in the terminal." };
  const existing = context.changeRequests.find((item) => item.state === "open");
  const actions: Action[] = [];
  if (uncommittedFileCount > 0) actions.push("commit");
  if (hasRemote && unpushedCommitCount > 0) actions.push("push");
  if (
    hostKind !== undefined &&
    existing === undefined &&
    headBranch !== baseBranch &&
    aheadOfBase > 0 &&
    (context.neverLeftMachine || unpushedCommitCount === 0)
  )
    actions.push("openChangeRequest");
  const [primary, other] = actions;
  const alternate = hasRemote && behindBase > 0 ? "pull" : other;
  const facts: string[] = [];
  if (aheadOfBase > 0 && primary !== "openChangeRequest")
    facts.push(
      `${formatCount(aheadOfBase)} commit${aheadOfBase === 1 ? "" : "s"} ahead of ${baseBranch}`,
    );
  if (behindBase > 0) facts.push(`${formatCount(behindBase)} behind ${baseBranch}`);
  if (uncommittedFileCount > 0)
    facts.push(
      `${formatCount(uncommittedFileCount)} file${uncommittedFileCount === 1 ? "" : "s"} uncommitted`,
    );
  else if (primary === "push") facts.push("Everything committed · not pushed");
  else if (primary === "openChangeRequest") facts.push(`Pushed · no ${request}`);
  if (existing !== undefined) facts.push(`${requestLabel(hostKind, existing.number)} open`);
  return {
    sentence: facts.join(" · ") || "Everything committed",
    ...(primary === undefined ? {} : { primary }),
    ...(alternate === undefined ? {} : { alternate }),
  };
}

function ShipButton({
  bridge,
  context,
  label,
  isCurrent,
  waitReason,
  isPrimary,
  request,
  open,
  progress,
  confirmed,
}: {
  readonly bridge: PlatformBridge;
  readonly context: GitBranchContextReadResponse;
  readonly label: string;
  readonly isCurrent: boolean;
  readonly waitReason: string | undefined;
  readonly isPrimary: boolean;
  readonly request: GitActionPreviewRequest | undefined;
  readonly open: (() => void) | undefined;
  readonly progress: Progress;
  readonly confirmed: (() => void) | undefined;
}): React.JSX.Element {
  const { preview, failure, retry } = usePreview(bridge, context, isCurrent ? request : undefined);
  const canOpen = open !== undefined;
  const waiting = waitReason !== undefined;
  return (
    <>
      <HoverLabel text={waiting ? waitReason : undefined} textRole="description">
        <button
          type="button"
          className={`meridian-action-button meridian-action-button--compact ${isPrimary ? "meridian-accent-fill" : "meridian-action-button--outline"}`}
          disabled={!isCurrent || (!canOpen && !waiting && preview === undefined)}
          aria-disabled={waiting}
          onClick={() => {
            if (waiting) return;
            if (canOpen) open();
            else if (request !== undefined && preview !== undefined)
              progress.execute(
                { ...request, previewKey: preview.previewKey },
                preview.commands,
                confirmed,
              );
          }}
        >
          {label}
        </button>
      </HoverLabel>
      {failure !== undefined && (
        <div className="meridian-ship__line">
          {failure} <TryAgainButton onPress={retry} />
        </div>
      )}
      {preview !== undefined && (
        <details className="meridian-ship__commands">
          <summary>Exact commands</summary>
          {preview.commands.map((command) => (
            <code key={command}>{command}</code>
          ))}
        </details>
      )}
    </>
  );
}

function Commands({
  progress,
  isCurrent,
  waitReason,
}: {
  readonly progress: Progress;
  readonly isCurrent: boolean;
  readonly waitReason: string | undefined;
}): React.JSX.Element {
  const clock = useClock();
  return (
    <details open className="meridian-ship__commands">
      <summary>Exact commands</summary>
      {progress.frame === undefined && !progress.streamFailed && (
        <LoadingNotice clock={clock} title="Loading…" />
      )}
      {progress.frame?.commands.map((command) => (
        <div key={command.index} data-state={command.state}>
          <div className="meridian-ship__line">
            <code>
              {command.state === "done" ? "✓ " : command.state === "failed" ? "✗ " : ""}
              {progress.commands?.[command.index]}
            </code>
            {command.state === "running" && "running"}
            {command.state === "failed" && progress.retry !== undefined && (
              <TryAgainButton
                disabled={!isCurrent}
                waitReason={waitReason}
                onPress={progress.retry}
              />
            )}
          </div>
          {command.state === "failed" && (
            <>
              <code>{command.output}</code>
              <button type="button" className="meridian-clickable-word" onClick={progress.close}>
                Close
              </button>
            </>
          )}
        </div>
      ))}
      {progress.streamFailed && (
        <div className="meridian-ship__line">
          Couldn't load progress <TryAgainButton onPress={progress.follow} />
          <button type="button" className="meridian-clickable-word" onClick={progress.close}>
            Close
          </button>
        </div>
      )}
    </details>
  );
}
