import "./PlanCard.css";

import type { PlanHandOffStep } from "@ai-sidekicks/contracts/plan";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { AnsweredOn } from "#renderer/components/AnsweredOn/AnsweredOn.js";
import { useDisplayedCards } from "../hooks/useDisplayedCards.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useDismissCompletionOnCard } from "#renderer/hooks/useComposerControls.js";
import { refusedActCause, refusedActWords, refusalCause } from "#renderer/lib/code-words.js";
import { formatWireString, quantity } from "#renderer/lib/wire/figures.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { DraftLineCaret } from "../draft-line/send/controller-contract.js";
import { FreshSessionButton } from "./FreshSessionButton.js";
import { usePlanDecisions } from "./hooks/usePlanDecisions.js";

/** The question replaces the working line until a person answers or the hold ends. */
export function PlanCard(props: PlanCardProps): React.JSX.Element {
  const { bridge, session, sessionId, caret } = props;
  const { state, unavailable, retry, resolve, sending, failed } = usePlanDecisions(
    bridge,
    props.frameStore,
    session,
    sessionId,
    caret,
    props.openSession,
  );
  const pending = state.kind === "loaded" ? state.value : undefined;
  const waiting =
    sending?.verdict === "fresh" && sending.planId !== pending?.waiting?.planId
      ? undefined
      : pending?.waiting;
  const failures = pending?.failures ?? [];
  const { receipt } = useDisplayedCards(
    "plan",
    waiting ? [{ kind: "plan", id: waiting.planId }] : [],
  );
  useDismissCompletionOnCard(waiting?.planId);
  const isHandingOff = sending?.verdict === "fresh" || (!waiting && pending?.isHandingOff);
  const deviceName = useDeviceName(!waiting && !isHandingOff ? receipt?.deviceId : undefined);
  const shownFailures = failures.filter(({ failure }) => sending?.planId !== failure.planId);
  const notice = (waiting && !isHandingOff) || shownFailures.length > 0 ? unavailable : undefined;
  useAnnounceWhenChanged(pending ? (notice ?? null) : undefined, "polite", {
    isReadSettlement: true,
  });
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(bridge),
    waiting !== undefined || failures.length > 0,
  );
  const entry = listedSessionOf(directory, sessionId);
  const isSending = sending !== undefined;
  const refusal =
    failed?.request.planId === waiting?.planId && failed?.refusal.code !== "plan.handOffUnfinished"
      ? failed?.refusal
      : undefined;
  return (
    <>
      {!waiting && !isHandingOff && props.children}
      {!waiting && !isHandingOff && receipt?.deviceId && <AnsweredOn name={deviceName} />}
      {state.kind === "failed" && (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load plans", state.refusal)}
          attempt={state.refusal}
          isQuiet
          onTryAgain={state.retryStanding === "spent" ? retry : undefined}
        />
      )}
      {(waiting || isHandingOff) && (
        <section className="meridian-composer-plan" aria-label="Plan">
          <span className="meridian-composer-plan__eyebrow">Plan</span>
          {waiting && <strong>{formatWireString(waiting.title)}</strong>}
          {isHandingOff ? (
            <AnnouncedLine
              element="span"
              words="Handing the plan to a fresh session…"
              politeness="polite"
              isBusy
            />
          ) : waiting ? (
            <>
              <span className="meridian-composer-plan__summary">
                {quantity(waiting.stepCount, "step")} · {quantity(waiting.fileCount, "file")} ·
                nothing changed yet
              </span>
              {unavailable ? (
                <p>{unavailable}</p>
              ) : (
                <div className="meridian-composer-plan__actions">
                  <button
                    type="button"
                    className="meridian-action-button meridian-action-button--outline"
                    disabled={isSending}
                    onClick={() => resolve({ sessionId, planId: waiting.planId, verdict: "keep" })}
                  >
                    Keep planning
                  </button>
                  <FreshSessionButton
                    key={waiting.planId}
                    bridge={bridge}
                    entry={entry}
                    disabled={isSending}
                    choose={(fresh) =>
                      resolve({ sessionId, planId: waiting.planId, verdict: "fresh", fresh })
                    }
                  />
                  <button
                    type="button"
                    className="meridian-action-button meridian-accent-fill"
                    disabled={isSending}
                    onClick={() => resolve({ sessionId, planId: waiting.planId, verdict: "build" })}
                  >
                    Build it
                  </button>
                </div>
              )}
              {!unavailable &&
                refusal &&
                failed &&
                (failed.request.verdict === "fresh" ? (
                  <FailedHandOff
                    step="birth"
                    isChat={entry?.shape === "chat"}
                    cause={
                      refusedActCause(refusal) ??
                      refusalCause(refusal.code, refusal.reason, refusal.detail)
                    }
                    disabled={isSending}
                    retry={() => resolve(failed.request)}
                  />
                ) : (
                  <InlineRefusal
                    code={refusal.code}
                    detail={refusedActWords("answer the plan", refusal)}
                    attempt={refusal}
                    onTryAgain={() => resolve(failed.request)}
                  />
                ))}
            </>
          ) : null}
        </section>
      )}
      {shownFailures.map(({ failure, fresh }) => (
        <FailedHandOff
          key={failure.planId}
          step={failure.step}
          unavailable={unavailable}
          cause={
            failed?.request.planId === failure.planId &&
            failed.refusal.code !== "plan.handOffUnfinished"
              ? (refusedActCause(failed.refusal) ?? failed.refusal.detail)
              : failure.cause
          }
          isChat={entry?.shape === "chat"}
          disabled={isSending}
          retry={() => resolve({ sessionId, planId: failure.planId, verdict: "fresh", fresh })}
        />
      ))}
    </>
  );
}

interface PlanCardProps {
  readonly frameStore: WindowStore;
  readonly session: SessionStore;
  readonly sessionId: SessionId;
  readonly bridge: PlatformBridge;
  readonly caret: DraftLineCaret;
  readonly openSession: (sessionId: SessionId) => void;
  readonly children: React.ReactNode;
}

const STEP_NAMES: Readonly<Record<PlanHandOffStep, string>> = {
  birth: "Session setup",
  bind: "Worktree setup",
  transcriptFile: "Transcript copy",
  seedPlan: "Plan copy",
  activation: "Mode switch",
  seedMessage: "Plan delivery",
};

function FailedHandOff(props: {
  readonly step: PlanHandOffStep;
  readonly unavailable?: string | undefined;
  readonly cause: string;
  readonly isChat: boolean;
  readonly disabled: boolean;
  readonly retry: () => void;
}): React.JSX.Element {
  const step = props.isChat && props.step === "bind" ? "Folder setup" : STEP_NAMES[props.step];
  const line = `${step}: ${formatWireString(props.cause)}`;
  return (
    <div className="meridian-composer-plan__failure">
      <strong>Couldn't build in a fresh session</strong>
      <div className="meridian-composer-plan__cause">
        <AnnouncedLine element="span" words={line} politeness="assertive" />
        {props.unavailable ? (
          <span>{props.unavailable}</span>
        ) : (
          <TryAgainButton disabled={props.disabled} onPress={props.retry} />
        )}
      </div>
    </div>
  );
}
