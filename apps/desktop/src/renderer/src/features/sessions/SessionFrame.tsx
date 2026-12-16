import "./SessionFrame.css";

import type { SessionShape } from "@ai-sidekicks/contracts/session/methods";
import { useMemo, type ReactNode } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import { SessionDestinationsContext } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { sessionDestinationActs } from "./destination-acts.js";
import { SessionHeader } from "./header/components/SessionHeader.js";
import {
  SessionPaneLayout,
  type SessionPaneLayoutProps,
} from "./pane-layout/components/SessionPaneLayout.js";

/** The conversation, with side panes only once there is a session to open them on. */
export interface SessionFrameProps {
  readonly context: Pick<ScreenContext, "frameStore" | "draftStore">;
  readonly sessionId: string | undefined;
  readonly draftShape?: SessionShape;
  readonly transcript: ReactNode;
  readonly composer: ReactNode;
  readonly resting?: boolean;
  readonly workingLine?: ReactNode;
  readonly panes?: Omit<SessionPaneLayoutProps, "conversation" | "sessionId">;
}

/** The same header, conversation and composer space before and after the first send. */
export function SessionFrame(props: SessionFrameProps): React.JSX.Element {
  const clock = useClock();
  const { frameStore, draftStore } = props.context;
  const destinations = useMemo(
    () => sessionDestinationActs({ frameStore, draftStore }),
    [frameStore, draftStore],
  );
  const workingLine = (
    <ErrorBoundary regionName="status" clock={clock}>
      {props.workingLine}
    </ErrorBoundary>
  );
  const conversation = (
    <div className="meridian-session-screen__conversation">
      <div className="meridian-session-screen__head">
        <ErrorBoundary regionName="session header" clock={clock}>
          <SessionHeader sessionId={props.sessionId} draftShape={props.draftShape} />
        </ErrorBoundary>
      </div>
      <div className="meridian-session-screen__transcript">{props.transcript}</div>
      {props.composer === null ? (
        workingLine
      ) : (
        <div
          className="meridian-session-screen__composer"
          data-resting={props.resting === true ? "" : undefined}
          aria-hidden={props.resting}
          inert={props.resting}
        >
          {workingLine}
          <ErrorBoundary regionName="message box" clock={clock}>
            {props.composer}
          </ErrorBoundary>
        </div>
      )}
    </div>
  );
  return (
    <SessionDestinationsContext value={destinations}>
      <div className="meridian-session-screen" ref={carryFlowHeight}>
        {props.panes === undefined ? (
          conversation
        ) : (
          <SessionPaneLayout
            {...props.panes}
            sessionId={props.sessionId}
            conversation={conversation}
          />
        )}
      </div>
    </SessionDestinationsContext>
  );
}

/**
 * Write the height the transcript and the composer share onto the screen as
 * `--meridian-session-flow-height`. The transcript's row takes up whatever the head and the
 * composer leave, so it resizes whenever any of them does, and is the one box observed; the sum
 * holds still while the draft grows, since the draft's growth comes out of that row.
 */
function carryFlowHeight(screen: HTMLElement | null): (() => void) | undefined {
  if (screen === null) {
    // A ref callback that returned a cleanup is never called with null.
    return undefined;
  }
  const transcript = screen.querySelector(".meridian-session-screen__transcript");
  if (transcript === null) {
    throw new Error("The session screen drew no transcript to measure.");
  }
  return observeElementResize(transcript, () => {
    const composer = screen.querySelector<HTMLElement>(".meridian-session-screen__composer");
    // The composer's box inside its top edge, fractional: a rounded height would move the sum as
    // the draft grows.
    const composerHeight =
      composer === null
        ? 0
        : composer.getBoundingClientRect().height - (composer.offsetHeight - composer.clientHeight);
    const flowHeight = transcript.getBoundingClientRect().height + composerHeight;
    screen.style.setProperty("--meridian-session-flow-height", `${String(flowHeight)}px`);
  });
}
