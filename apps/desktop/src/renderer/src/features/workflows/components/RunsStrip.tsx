import type { WorkflowNewRunHoldState } from "@ai-sidekicks/contracts/workflow/run/new-run-hold";

import { WorkflowRefusal } from "./WorkflowRefusal.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { WorkflowCallState } from "../hooks/useWorkflowCall.js";
import type { NextWaiting } from "../hooks/useWorkflowsScreen.js";
import type { WorkflowNoticeFeedState } from "../notice-feed.js";
import { ActionButton } from "./ActionButton.js";

/** The Runs list and detail share the next waiting run and the daemon-wide start switch. */
export function RunsStrip(props: {
  readonly nextWaiting: NextWaiting;
  readonly readAttentionAgain: () => void;
  readonly isRunPageOpen: boolean;
  readonly onOpenRun: (workflowRunId: string) => void;
  readonly feedState: WorkflowNoticeFeedState;
  readonly pauseAct: WorkflowCallState<WorkflowNewRunHoldState>;
  readonly onSetPaused: (paused: boolean) => void;
}): React.JSX.Element {
  const { nextWaiting, feedState, pauseAct } = props;
  const nextRunId = nextWaiting.kind === "loaded" ? nextWaiting.workflowRunId : undefined;
  const isOnlyOpenRunWaiting = nextWaiting.kind === "loaded" && nextWaiting.isOnlyOpenRunWaiting;
  const pause = feedState.kind === "open" ? feedState.pause : undefined;
  return (
    <div className="meridian-workflows-strip">
      <HoverLabel
        text={isOnlyOpenRunWaiting ? "Only this run needs an answer" : undefined}
        textRole="description"
      >
        <ActionButton
          disabled={nextRunId === undefined}
          focusableWhenDisabled={isOnlyOpenRunWaiting}
          onClick={() => {
            if (nextRunId !== undefined) {
              props.onOpenRun(nextRunId);
            }
          }}
        >
          {nextWaitingWords(nextWaiting)}
        </ActionButton>
      </HoverLabel>
      {nextWaiting.kind === "failed" && props.isRunPageOpen ? (
        <WorkflowRefusal
          action="load pending runs"
          refusal={nextWaiting.refusal}
          onTryAgain={props.readAttentionAgain}
        />
      ) : null}
      {pause?.held === true ? (
        <span className="meridian-workflows-strip__hold-note">
          Current runs finish. Waiting runs start in order when you switch this off.
        </span>
      ) : null}
      {feedState.kind === "failed" ? (
        <WorkflowRefusal action="follow runs" refusal={feedState.refusal} />
      ) : (
        <PauseSwitch pause={pause} act={pauseAct} onSetPaused={props.onSetPaused} />
      )}
    </div>
  );
}

function nextWaitingWords(nextWaiting: NextWaiting): string {
  if (nextWaiting.kind !== "loaded") {
    return "Next waiting";
  }
  return nextWaiting.workflowRunId === undefined
    ? "Nothing waiting"
    : `Next waiting (${formatCount(nextWaiting.count)})`;
}

function PauseSwitch(props: {
  readonly pause: WorkflowNewRunHoldState | undefined;
  readonly act: WorkflowCallState<WorkflowNewRunHoldState>;
  readonly onSetPaused: (paused: boolean) => void;
}): React.JSX.Element {
  const { pause, act } = props;
  const isPaused = pause?.held === true;
  const waiting =
    pause !== undefined && pause.waitingStartCount > 0
      ? ` · ${formatCount(pause.waitingStartCount)} waiting`
      : "";
  const status = isPaused ? "New runs paused" : "New runs resumed";
  useAnnounceWhenChanged(pause === undefined ? undefined : status + waiting, "polite", {
    isReadSettlement: true,
  });
  return (
    <span className="meridian-workflows-strip__pause">
      <Switch
        label={`Pause new runs${waiting}`}
        checked={isPaused}
        disabled={pause === undefined || act.kind === "sending"}
        onCheckedChange={props.onSetPaused}
      />
      {act.kind === "refused" ? (
        <WorkflowRefusal
          action={isPaused ? "resume new runs" : "pause new runs"}
          refusal={act.refusal}
        />
      ) : null}
    </span>
  );
}
