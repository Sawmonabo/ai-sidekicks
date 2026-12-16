import "./ShipStrip.css";
import { useCallback, useState } from "react";
import type {
  GitActionPreviewRequest,
  GitBranchContextReadResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { isLiveRunState, readRunState } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectOfSession } from "#renderer/store/projects/list.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useBranchContext } from "../hooks/useBranchContext.js";
import { usePreview, useShipAction } from "../hooks/useShipAction.js";
import { ShipForm } from "./ShipForm.js";

interface ShipStripProps {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
}

type FormAction = "commit" | "openChangeRequest";
type Action = GitActionPreviewRequest["act"];
type Progress = ReturnType<typeof useShipAction>;
const WAIT_REASON = "Wait for the run to finish";

/** A plain folder has changes to review but no Git status or actions. */
export function ShipStrip({ bridge, session }: ShipStripProps): React.JSX.Element | null {
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge));
  const entry = listedSessionOf(directory, session.sessionId);
  const projects = useProjectList(projectListFeedFor(bridge));
  const project = projectOfSession(projects, entry);
  if (
    entry?.shape !== "project" ||
    entry.workflowDefinitionId !== undefined ||
    project?.vcsType !== "git" ||
    project.repoMountId === null ||
    !canUseProjectFolder(project)
  )
    return null;
  return (
    <BranchActions
      key={project.repoMountId}
      bridge={bridge}
      session={session}
      sessionId={entry.sessionId}
      hasWork={entry.workStartedAt !== undefined}
      repoMountId={project.repoMountId}
    />
  );
}

function BranchActions({
  bridge,
  session,
  sessionId,
  repoMountId,
  hasWork,
}: ShipStripProps & {
  readonly hasWork: boolean;
  readonly sessionId: SessionId;
  readonly repoMountId: RepoMountId;
}): React.JSX.Element | null {
  const { read, state } = useBranchContext(bridge, session, sessionId);
  const clock = useClock();
  const runs = useSessionPartition(session, "run");
  const isLive =
    hasWork ||
    Object.values(runs).some((run) => {
      const current = run.state === undefined ? undefined : readRunState(run.state);
      return current !== undefined && isLiveRunState(current);
    });
  const [form, setForm] = useState<FormAction>();
  const refresh = useCallback(
    (success: boolean) => {
      if (success) setForm(undefined);
      read.refresh("user-request");
    },
    [read],
  );
  const progress = useShipAction(bridge, sessionId, refresh);
  if (state.kind === "not-loaded")
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (state.kind === "failed")
    return (
      <div className="meridian-ship">
        <div className="meridian-ship__line">
          Couldn't load git status <TryAgainButton onPress={() => refresh(false)} />
        </div>
        {progress.active && <Commands progress={progress} isLive={isLive} />}
      </div>
    );
  const context = state.value;
  const { primary, alternate, sentence, request } = branchActions(context);
  const labels = {
    commit: "Commit",
    push: "Push",
    pull: "Pull",
    openChangeRequest: `Open ${request}`,
  };
  const selected = form === primary || form === alternate ? form : undefined;
  const close = () => {
    progress.close();
    setForm(undefined);
  };
  const actionButton = (act: Action, isPrimary: boolean, values?: GitActionPreviewRequest) => (
    <ShipButton
      key={act}
      bridge={bridge}
      context={context}
      label={labels[act]}
      isPrimary={isPrimary}
      isLive={isLive}
      progress={progress}
      request={act === "push" || act === "pull" ? { act, sessionId } : values}
      open={
        act === "commit" || act === "openChangeRequest"
          ? () => {
              progress.close();
              setForm(act);
            }
          : undefined
      }
      isForm={selected !== undefined}
    />
  );
  return (
    <section className="meridian-ship" aria-label="Git actions">
      <div className="meridian-ship__line">
        <code>{context.headBranch}</code>
        <span>{sentence}</span>
      </div>
      {selected !== undefined ? (
        <ShipForm
          key={JSON.stringify([context.headBranch, selected])}
          bridge={bridge}
          sessionId={sessionId}
          repoMountId={repoMountId}
          context={context}
          act={selected}
          disabled={progress.active}
          submit={(request) => actionButton(selected, true, request)}
          cancel={close}
        />
      ) : (
        !progress.active && (
          <div className="meridian-ship__buttons">
            {primary !== undefined && actionButton(primary, true)}
            {alternate !== undefined && actionButton(alternate, false)}
          </div>
        )
      )}
      {progress.active && <Commands progress={progress} isLive={isLive} />}
      {progress.error !== undefined && (
        <div className="meridian-ship__line">
          {progress.error}
          <TryAgainButton
            onPress={() => {
              progress.close();
              refresh(false);
            }}
          />
        </div>
      )}
      {context.changeRequests.some((item) => item.state === "open") && (
        <span>
          Merge from {context.hostKind === "gitlab" ? "GitLab" : "GitHub"} when checks are green.
        </span>
      )}
    </section>
  );
}

function branchActions(context: GitBranchContextReadResponse): {
  readonly primary?: Action;
  readonly alternate?: Action;
  readonly sentence: string;
  readonly request: string;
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
  const request = hostKind === "gitlab" ? "merge request" : "pull request";
  if (pendingOperation !== undefined)
    return {
      request,
      sentence: `A ${pendingOperation.kind} is in progress — run ${pendingOperation.endCommand} in the terminal.`,
    };
  if (headBranch === "HEAD")
    return { request, sentence: "Detached HEAD · switch branches in the terminal." };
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
  if (existing !== undefined)
    facts.push(`${hostKind === "gitlab" ? "MR !" : "PR #"}${existing.number} open`);
  return {
    request,
    sentence: facts.join(" · ") || "Everything committed",
    ...(primary === undefined ? {} : { primary }),
    ...(alternate === undefined ? {} : { alternate }),
  };
}

function ShipButton({
  bridge,
  context,
  label,
  isLive,
  isPrimary,
  request,
  open,
  isForm,
  progress,
}: {
  readonly bridge: PlatformBridge;
  readonly context: GitBranchContextReadResponse;
  readonly label: string;
  readonly isLive: boolean;
  readonly isPrimary: boolean;
  readonly request: GitActionPreviewRequest | undefined;
  readonly open: (() => void) | undefined;
  readonly isForm: boolean;
  readonly progress: Progress;
}): React.JSX.Element {
  const { preview, failed, retry } = usePreview(bridge, context, request);
  const canOpen = !isForm && open !== undefined;
  return (
    <>
      <HoverLabel text={isLive && !canOpen ? WAIT_REASON : undefined} textRole="description">
        <button
          type="button"
          className={`meridian-action-button meridian-action-button--compact ${isPrimary ? "meridian-accent-fill" : "meridian-action-button--outline"}`}
          disabled={!canOpen && !isLive && preview === undefined}
          aria-disabled={!canOpen && isLive}
          onClick={() => {
            if (canOpen) open();
            else if (request !== undefined && preview !== undefined && !isLive)
              progress.execute({ ...request, previewKey: preview.previewKey });
          }}
        >
          {label}
        </button>
      </HoverLabel>
      {failed && (
        <div className="meridian-ship__line">
          Couldn't load commands <TryAgainButton onPress={retry} />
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
  isLive,
}: {
  readonly progress: Progress;
  readonly isLive: boolean;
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
              {command.text}
            </code>
            {command.state === "running" && "running"}
            {command.state === "failed" && progress.retry !== undefined && (
              <HoverLabel text={isLive ? WAIT_REASON : undefined} textRole="description">
                <span>
                  <TryAgainButton disabled={isLive} onPress={progress.retry} />
                </span>
              </HoverLabel>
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
