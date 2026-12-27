import "./WorktreeSetupLine.css";

import { Popover } from "@base-ui/react/popover";

import { useEffect, useMemo, useState, type ReactNode } from "react";

import type { WorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";
import type {
  WorktreeSetupControl,
  WorktreeSetupStatus,
  WorktreeSetupStepState,
} from "@ai-sidekicks/contracts/worktree/setup";
import { WORKTREE_SETUP_STREAM } from "#shared/daemon/streams.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { WorkingIndicator } from "#renderer/components/WorkingIndicator/WorkingIndicator.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { TRANSIENT_STATUS_DURATION_MS } from "#renderer/lib/transient-status.js";
import { formatUnitDuration, formatWireString } from "#renderer/lib/wire/figures.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useLatestFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";

/** Follow the newest tree's setup even when its creation has scrolled out of the transcript. */
export function WorktreeSetupLine(props: SetupProps): ReactNode {
  const events = useSessionStore(props.sessionStore, selectStandingEvents);
  const created = events.find((event) => event.kind === "worktree.created");
  const id = created === undefined ? undefined : payloadOf(created, "worktree.created")?.worktreeId;
  return id === undefined ? null : (
    <SetupSteps {...props} key={id} worktreeId={heldIdAsWireId<WorktreeId>(id)} />
  );
}

type SetupProps = Pick<ComposerProps, "sessionStore" | "bridge" | "frameStore">;

const STEP_WORDS: Record<WorktreeSetupStepState, string> = {
  pending: "Pending",
  running: "Running",
  succeeded: "Succeeded",
  canceled: "Canceled",
  failed: "Failed",
};

const SETUP_WORDS: Record<Exclude<WorktreeSetupStatus["state"], "notRun">, string> = {
  running: "Setting up worktree",
  failed: "Worktree setup failed",
  canceling: "Canceling worktree setup…",
  canceled: "Worktree setup canceled",
  succeeded: "Worktree ready",
};

function finished(status: WorktreeSetupStatus): boolean {
  return status.state === "notRun" || status.state === "succeeded";
}

function SetupSteps(props: SetupProps & { readonly worktreeId: WorktreeId }): ReactNode {
  const { worktreeId, bridge, sessionStore, frameStore } = props;
  const request = useMemo(() => ({ worktreeId }), [worktreeId]);
  const { reply, retry } = useLatestFrame(bridge, WORKTREE_SETUP_STREAM, request, finished);
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge));
  const session = listedSessionOf(directory, sessionStore.sessionId);
  const projectId = session?.shape === "project" ? session.projectId : undefined;
  const [expanded, setExpanded] = useState(false);
  const locale = useClockLocale();
  const [wasVisible, setWasVisible] = useState(false);
  const clock = useClock();
  const state = reply?.status === "served" ? reply.value.state : undefined;
  useEffect(() => {
    if (state !== undefined && state !== "succeeded" && state !== "notRun") setWasVisible(true);
    if (state !== "succeeded" || !wasVisible || expanded) return undefined;
    const handle = clock.scheduleTimeout(() => setWasVisible(false), TRANSIENT_STATUS_DURATION_MS);
    return () => clock.cancel(handle);
  }, [state, clock, wasVisible, expanded]);
  if (reply === undefined) return null;
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail="Couldn't load worktree setup"
        onTryAgain={retry}
        isQuiet
      />
    );
  }
  const { attemptId, steps } = reply.value;
  if (attemptId === undefined || state === "notRun" || state === undefined) return null;
  if (state === "succeeded" && !wasVisible) return null;
  const current =
    steps.find(
      (step) => step.state === "running" || step.state === "failed" || step.state === "canceled",
    ) ?? steps.find((step) => step.state === "pending");
  const title = SETUP_WORDS[state];
  const action = current === undefined ? title : title + " · " + formatWireString(current.label);
  return (
    <div className="meridian-working-line">
      <span className="meridian-composer-activity">
        {state === "running" ? <WorkingIndicator /> : null}
        <Popover.Root open={expanded} onOpenChange={setExpanded}>
          <HoverLabel text="Worktree setup steps" textRole="description">
            <Popover.Trigger className="meridian-clickable-word meridian-working-line__action">
              <AnnouncedLine
                element="span"
                attempt={attemptId}
                words={action}
                politeness={state === "failed" ? "assertive" : "polite"}
              />
            </Popover.Trigger>
          </HoverLabel>
          <OverlayPopoverPopup
            className="meridian-composer-popover meridian-composer-working-menu"
            side="top"
            sideOffset={4}
          >
            <Popover.Title className="meridian-composer-task-count">Worktree setup</Popover.Title>
            <ol className="meridian-worktree-steps">
              {steps.map((step, index) => (
                <li key={index}>
                  <WireFigure value={step.label} /> · {STEP_WORDS[step.state]}
                  {step.elapsedMs === undefined
                    ? null
                    : " · " + formatUnitDuration(step.elapsedMs, locale)}
                  {step.error === undefined ? null : (
                    <InlineRefusal isQuiet code="worktree-setup-failed" detail={step.error} />
                  )}
                  {step.output === undefined ? null : <pre>{formatWireString(step.output)}</pre>}
                </li>
              ))}
            </ol>
            {projectId === undefined ? null : (
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() =>
                  frameStore.navigate({ kind: "settings", page: "projects", selection: projectId })
                }
              >
                Edit setup steps
              </button>
            )}
          </OverlayPopoverPopup>
        </Popover.Root>
      </span>
      {state === "running" ||
      ((state === "failed" || state === "canceled") && current?.stage !== "makeTree") ? (
        <SetupAction
          key={attemptId + state}
          bridge={bridge}
          request={{ worktreeId, attemptId }}
          cancel={state === "running"}
        />
      ) : null}
    </div>
  );
}

function SetupAction({
  bridge,
  request,
  cancel,
}: Pick<SetupProps, "bridge"> & {
  readonly request: WorktreeSetupControl;
  readonly cancel: boolean;
}): ReactNode {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={pending}
        onClick={() => {
          setFailure(undefined);
          setPending(true);
          const answer = callDaemon(
            bridge,
            cancel ? "worktree.setup.cancel" : "worktree.setup.retry",
            request,
          );
          void answer.then((result) => {
            setPending(false);
            if (result.status === "refused") setFailure(result.refusal.detail);
          });
        }}
      >
        {cancel ? "Cancel" : "Retry"}
      </button>
      {failure === undefined ? null : (
        <InlineRefusal isQuiet code="worktree-setup-refused" detail={failure} />
      )}
    </>
  );
}
