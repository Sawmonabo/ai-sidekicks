import "./SessionHeader.css";

import type { ReviewMenu } from "../hooks/useReviewMenu.js";
import type { SessionShape } from "@ai-sidekicks/contracts/session/methods";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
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
  const title = useSessionHeaderRead(props.sessionId, props.draftShape);
  return (
    <header className="meridian-session-header" aria-label="Session">
      <span className="meridian-session-header__identity">
        {title === undefined ? null : <SessionTitle title={title} />}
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
      {props.sessionId === undefined ? null : <SessionMenu />}
    </header>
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
