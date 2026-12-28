// One of a session's five states, sized from its line's text and named on hover.

import "./StatusDot.css";

import type { SessionActivity } from "@ai-sidekicks/contracts/session/directory";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";

/** The word that names each state, on the dot's hover and at the end of its row's spoken name. */
export const STATUS_DOT_WORDS: Readonly<Record<SessionActivity, string>> = {
  running: "Working",
  waiting: WAITING_ON_YOU_WORDS,
  done: "Done",
  failed: "Failed",
  idle: "Idle",
};

/**
 * The dot for `state`. It is hidden from assistive technology, so the line it sits on speaks the
 * state's word itself.
 */
export function StatusDot(props: {
  readonly state: SessionActivity;
  readonly unseen?: boolean;
}): React.JSX.Element {
  return (
    <HoverLabel text={STATUS_DOT_WORDS[props.state]} textRole="spoken">
      <span
        className={`meridian-status-dot meridian-status-dot--${props.state}`}
        data-unseen={props.unseen || undefined}
        aria-hidden="true"
      />
    </HoverLabel>
  );
}
