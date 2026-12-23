import "./PlanDocument.css";

import { useContext } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import { LoadingNotice } from "../LoadingNotice/LoadingNotice.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { BlockCopyRendererContext } from "../Markdown/block-copy-offer.js";
import { collectFootnoteDefinitions } from "../Markdown/footnotes/collection.js";
import type { CodeSpanReader } from "../Markdown/highlight/code-span-reader.js";
import { MarkdownNodes, type MarkdownRenderContext } from "../Markdown/MarkdownNodes.js";
import { linkDefinitionsOf } from "../Markdown/parse/definition-preamble.js";
import { usePlanMarkdown } from "./hooks/usePlanMarkdown.js";
import { usePlanSelection } from "./hooks/usePlanSelection.js";

/** The document and its provenance, shared by the conversation and the artifact reader. */
export interface PlanDocumentProps {
  readonly text: string;
  readonly clock: Clock;
  readonly codeSpanReader: CodeSpanReader;
  readonly planFilePath: string | undefined;
  readonly from: { readonly title: string; readonly open: (() => void) | undefined } | undefined;
  readonly onQuote: (text: string) => void;
}

/** Render the full plan and let the person move selected lines into an unsent reply. */
export function PlanDocument(props: PlanDocumentProps): React.JSX.Element {
  const { body, selection, quote } = usePlanSelection(props.onQuote);
  const { from, planFilePath } = props;
  return (
    <article className="meridian-plan-document" aria-label="Plan">
      <div className="meridian-plan-document__paper">
        <div ref={body} className="meridian-markdown">
          <PlanMarkdown
            text={props.text}
            clock={props.clock}
            codeSpanReader={props.codeSpanReader}
          />
        </div>
        {selection && (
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

function PlanMarkdown({
  text,
  clock,
  codeSpanReader,
}: Pick<PlanDocumentProps, "text" | "clock" | "codeSpanReader">): React.JSX.Element {
  const parsed = usePlanMarkdown(text);
  const renderCopy = useContext(BlockCopyRendererContext);
  if (!parsed) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (parsed.status === "failed") {
    return (
      <>
        <span>{parsed.reason}</span>
        <pre className="meridian-plan-document__source">{text}</pre>
      </>
    );
  }
  const nodes = parsed.root.children;
  const footnotes = collectFootnoteDefinitions(nodes);
  const context: MarkdownRenderContext = {
    isSettled: true,
    codeSpanReader,
    definedFootnoteIdentifiers: footnotes.definedIdentifiers,
    linkAddresses: new Map(
      linkDefinitionsOf(nodes).map(({ identifier, url }) => [identifier, url]),
    ),
    renderCopy,
    renderTable: undefined,
  };
  return (
    <>
      <MarkdownNodes nodes={nodes} context={context} />
      {footnotes.definitions.map((definition) => (
        <div key={definition.identifier}>
          <sup>{definition.label ?? definition.identifier}</sup>
          <MarkdownNodes nodes={definition.children} context={context} />
        </div>
      ))}
    </>
  );
}
