import { Collapsible } from "@base-ui/react/collapsible";
import { useId } from "react";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import type { RouteNavigation } from "#renderer/components/RouteLink/RouteLink.js";
import { WaitingWork } from "#renderer/components/WaitingWork/WaitingWork.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { UpdateReading } from "#renderer/store/update/reading.js";
import {
  availableReleaseLine,
  lastCheckedLine,
  UPDATE_FAILED_DETAIL,
  UPDATE_PATH_STEPS,
  updatePathStepOf,
  updateStateLine,
} from "./state-words.js";

/** The code the updater's reported failure rides on, for diagnostics. */
const UPDATE_FAILED_CODE = "update-failed";

/**
 * Renders each arm of the updater's state, with the update path under an arm that found one,
 * plus the read not having landed or being refused.
 */
export function UpdateReadOut(props: {
  readonly navigation: RouteNavigation;
  readonly reading: UpdateReading;
  /** The version this install runs, which the idle line names as the newest seen. */
  readonly runningVersion: string;
  /** The window's clock, which the reading line's delay runs on. */
  readonly clock: Clock;
  /** Does the failed step again, offered on the failure line. */
  readonly onTryAgain: () => void;
  /** Reads the updater's state again, offered on a failed read. */
  readonly onReadAgain: () => void;
}): React.JSX.Element {
  const { reading, clock } = props;
  const clockLocale = useClockLocale();
  // Generated, since two windows can render this block and a fixed id would tie one window's
  // label to the other's bar.
  const progressId = useId();
  const lastCheckedAt =
    reading.kind === "state" && reading.state.status === "idle"
      ? reading.state.lastCheckedAt
      : undefined;
  // Drawn again only when the age would read differently, on the window's clock.
  const nowMilliseconds = useRelativeTimesNow(
    clock,
    lastCheckedAt === undefined ? [] : [lastCheckedAt],
  );
  if (reading.kind === "not-read") {
    return <LoadingNotice clock={clock} placement="inline" title="Loading…" />;
  }
  if (reading.kind === "failed") {
    return (
      <InlineRefusal
        code={reading.refusal.code}
        detail={reading.refusal.detail}
        attempt={reading.refusal}
        onTryAgain={props.onReadAgain}
      />
    );
  }
  const { state } = reading;
  const pathStep = updatePathStepOf(state);
  const path =
    pathStep === undefined ? null : (
      <>
        {state.notes &&
        (state.status === "available" ||
          state.status === "downloading" ||
          state.status === "ready") ? (
          <Collapsible.Root key={state.version}>
            <Collapsible.Trigger className="meridian-disclosure-trigger">
              What changed
            </Collapsible.Trigger>
            <Collapsible.Panel className="meridian-settings-updates__notes">
              {state.notes}
            </Collapsible.Panel>
          </Collapsible.Root>
        ) : null}
        <UpdatePath currentStep={pathStep} />
      </>
    );
  if (state.status === "error") {
    // The fixed line and `Try again`; the updater's own message goes to the diagnostic log.
    return (
      <>
        <InlineRefusal
          code={UPDATE_FAILED_CODE}
          detail={UPDATE_FAILED_DETAIL[state.step]}
          onTryAgain={props.onTryAgain}
        />
        {path}
      </>
    );
  }
  const line = <FigureSentence parts={updateStateLine(state, props.runningVersion, clockLocale)} />;
  const isBusy =
    state.status === "checking" || state.status === "verifying" || state.status === "restarting";
  return (
    <>
      <p className="meridian-settings-page__state" aria-busy={isBusy ? true : undefined}>
        {state.status === "downloading" ? (
          <FigureSentence parts={availableReleaseLine(state, clockLocale)} />
        ) : (
          line
        )}
      </p>
      {state.status === "waiting" && (
        <WaitingWork
          className="meridian-settings-page__aside"
          work={state.waitingOn}
          navigation={props.navigation}
        />
      )}
      {state.status === "rolledBack" && (
        <p className="meridian-settings-page__aside">
          Back on <WireFigure value={props.runningVersion} />
        </p>
      )}
      {lastCheckedAt === undefined ? null : (
        <p className="meridian-settings-page__aside">
          <FigureSentence parts={lastCheckedLine(lastCheckedAt, nowMilliseconds, clockLocale)} />
        </p>
      )}
      {path}
      {state.status === "downloading" && (
        <>
          <label htmlFor={progressId}>
            {line} <WirePercentFigure percent={state.percent} />
          </label>
          <progress
            className="meridian-settings-page__progress"
            id={progressId}
            max={100}
            value={state.percent}
          />
        </>
      )}
    </>
  );
}

/** The update path as numbered steps: those behind the current one ticked, the current marked. */
function UpdatePath(props: {
  readonly currentStep: (typeof UPDATE_PATH_STEPS)[number];
}): React.JSX.Element {
  const currentIndex = UPDATE_PATH_STEPS.indexOf(props.currentStep);
  return (
    <ol className="meridian-settings-updates__path">
      {UPDATE_PATH_STEPS.map((step, index) => {
        const progress = index < currentIndex ? "done" : index === currentIndex ? "now" : "todo";
        return (
          <li
            key={step}
            className="meridian-settings-updates__step"
            data-progress={progress}
            aria-current={progress === "now" ? "step" : undefined}
          >
            <span className="meridian-settings-updates__label">
              {progress === "done" ? <Glyph name="check" /> : null}
              {step}
            </span>
          </li>
        );
      })}
    </ol>
  );
}
