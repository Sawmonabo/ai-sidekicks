import "./SessionHeader.css";

import type { ReviewMenu } from "../hooks/useReviewMenu.js";
import { useContext } from "react";
import type { SessionShape } from "@ai-sidekicks/contracts/session/methods";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { SessionConversion } from "../../components/SessionConversion.js";
import { SessionName } from "../../components/SessionName.js";
import { SessionRecovery } from "../../components/SessionRecovery.js";
import { SessionActionsContext } from "../../hooks/useSessionActions.js";
import { canEditSession } from "../../rows/lifecycle.js";
import { useSessionHeaderRead } from "../hooks/useSessionHeaderRead.js";
import { SessionMenu } from "./SessionMenu.js";
import { SessionTitle } from "./SessionTitle.js";

/** A draft already knows its shape. An open session reads its title from the live directory. */
export interface SessionHeaderProps {
  readonly sessionId: string | undefined;
  readonly review?: ReviewMenu | undefined;
  readonly previewReason?: string | undefined;
  readonly openPreview?: (() => void) | undefined;
  readonly draftShape: SessionShape | undefined;
}

/** Keep the title's place while the session list loads, without displaying a raw identifier. */
export function SessionHeader(props: SessionHeaderProps): React.JSX.Element {
  const views = useSessionViews();
  const actions = useContext(SessionActionsContext);
  const { title, entry } = useSessionHeaderRead(props.sessionId, props.draftShape);
  const name = title === undefined ? null : <SessionTitle title={title} />;
  const canRename = entry !== undefined && canEditSession(entry);
  return (
    <>
      <header className="meridian-session-header" aria-label="Session">
        <span
          className="meridian-session-header__identity"
          ref={actions?.edit?.kind === "rename" ? undefined : views.titleGrip}
          onDoubleClick={() => {
            if (canRename && actions?.edit?.kind !== "rename") {
              actions?.setEdit({ kind: "rename", source: "header", sessionId: entry.sessionId });
            }
          }}
        >
          {entry === undefined || actions === undefined ? (
            name
          ) : (
            <SessionName row={entry} source="header">
              {name}
            </SessionName>
          )}
        </span>
        {props.review && <ReviewControl review={props.review} />}
        {props.openPreview ? (
          <HoverLabel textRole="description" text={props.previewReason ?? "Preview"}>
            <button
              type="button"
              aria-label="Preview"
              className="meridian-session-header__pane"
              aria-disabled={props.previewReason !== undefined}
              onClick={props.openPreview}
            >
              <Glyph name="globe" />
            </button>
          </HoverLabel>
        ) : null}
        {entry === undefined ? null : <SessionMenu key={entry.sessionId} row={entry} />}
        {views.canCloseView ? (
          <HoverLabel text="Close session view" textRole="name">
            <button type="button" className="meridian-disclosure-trigger" onClick={views.closeView}>
              <Glyph name="close" />
            </button>
          </HoverLabel>
        ) : null}
      </header>
      {entry === undefined ? null : (
        <>
          <SessionConversion row={entry} source="header" />
          {entry.historyDamage === undefined ? null : (
            <SessionRecovery key={entry.sessionId} row={entry} damage={entry.historyDamage} />
          )}
        </>
      )}
    </>
  );
}

function ReviewControl({ review }: { readonly review: ReviewMenu }): React.JSX.Element {
  const { summary, reason, request } = review;
  return (
    <>
      {request && (
        <button type="button" className="meridian-clickable-word" onClick={request.open}>
          {request.label}
        </button>
      )}
      <HoverLabel textRole="description" text={reason ?? "Review"}>
        <button
          aria-label="Review"
          type="button"
          className="meridian-session-header__pane"
          aria-disabled={reason !== undefined}
          onClick={review.toggle}
        >
          {summary === undefined ? (
            "+… −…"
          ) : (
            <>
              <span className="meridian-session-header__added">
                +{formatCount(summary.additions)}
              </span>{" "}
              <span className="meridian-session-header__removed">
                −{formatCount(summary.deletions)}
              </span>
            </>
          )}
        </button>
      </HoverLabel>
    </>
  );
}
