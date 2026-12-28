import "./PlanDocument.css";

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { MarkdownDocument, type MarkdownDocumentProps } from "../Markdown/MarkdownDocument.js";
import { usePlanSelection } from "./hooks/usePlanSelection.js";
import { PLAN_BODY_ATTRIBUTE } from "./selection.js";

/** The document and its provenance, shared by the conversation and the artifact reader. */
export interface PlanDocumentProps extends MarkdownDocumentProps {
  readonly planFilePath: string | undefined;
  readonly from: { readonly title: string; readonly open: (() => void) | undefined } | undefined;
  readonly onQuote: (text: string) => void;
}

/** Render the full plan and let the person move selected lines into an unsent reply. */
export function PlanDocument(props: PlanDocumentProps): React.JSX.Element {
  const readOnly = useConversationLock()?.writer === "readOnly";
  const { body, selection, quote } = usePlanSelection(props.onQuote);
  const { from, planFilePath } = props;
  return (
    <article className="meridian-plan-document" aria-label="Plan">
      <div className="meridian-plan-document__paper">
        <div ref={body} className="meridian-markdown" {...{ [PLAN_BODY_ATTRIBUTE]: "" }}>
          <MarkdownDocument
            text={props.text}
            clock={props.clock}
            codeSpanReader={props.codeSpanReader}
          />
        </div>
        {!readOnly && selection && (
          <button
            type="button"
            className="meridian-plan-document__quote"
            style={selection.position}
            onMouseDown={(event) => event.preventDefault()}
            onClick={quote}
          >
            Quote in reply
          </button>
        )}
      </div>
      <footer className="meridian-plan-document__footer">
        {from ? (
          <>
            From ·{" "}
            {from.open ? (
              <button type="button" className="meridian-clickable-word" onClick={from.open}>
                {from.title}
              </button>
            ) : (
              from.title
            )}
          </>
        ) : (
          <>
            {planFilePath && <>Plan file · {lastPathSegment(planFilePath)} · </>}
            Nothing was changed
          </>
        )}
      </footer>
    </article>
  );
}
