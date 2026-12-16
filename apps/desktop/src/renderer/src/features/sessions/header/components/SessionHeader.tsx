import "./SessionHeader.css";

import type { SessionShape } from "@ai-sidekicks/contracts/session/methods";

import { useSessionHeaderRead } from "../hooks/useSessionHeaderRead.js";
import { SessionMenu } from "./SessionMenu.js";
import { SessionTitle } from "./SessionTitle.js";

/** A draft already knows its shape. An open session reads its title from the live directory. */
export interface SessionHeaderProps {
  readonly sessionId: string | undefined;
  readonly draftShape: SessionShape | undefined;
}

/** Keep the title's place while the session list loads, without displaying a raw identifier. */
export function SessionHeader(props: SessionHeaderProps): React.JSX.Element {
  const title = useSessionHeaderRead(props.sessionId, props.draftShape);
  return (
    <header className="meridian-session-header" aria-label="Session">
      <span className="meridian-session-header__identity">
        {title === undefined ? null : <SessionTitle title={title} />}
      </span>
      {props.sessionId === undefined ? null : <SessionMenu />}
    </header>
  );
}
