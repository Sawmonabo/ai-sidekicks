import { memo, useContext } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import { LoadingNotice } from "../LoadingNotice/LoadingNotice.js";
import { BlockCopyRendererContext } from "./block-copy-offer.js";
import { collectFootnoteDefinitions } from "./footnotes/collection.js";
import type { CodeSpanReader } from "./highlight/code-span-reader.js";
import { MarkdownNodes, type MarkdownRenderContext } from "./MarkdownNodes.js";
import { linkDefinitionsOf } from "./parse/definition-preamble.js";
import { useMarkdownDocument } from "./hooks/useMarkdownDocument.js";

/** The complete source and the services used to draw it. */
export interface MarkdownDocumentProps {
  readonly text: string;
  readonly clock: Clock;
  readonly codeSpanReader: CodeSpanReader;
}

/** Draw a settled document with its own references and footnotes. */
export const MarkdownDocument: React.NamedExoticComponent<MarkdownDocumentProps> = memo(
  function MarkdownDocument({
    text,
    clock,
    codeSpanReader,
  }: MarkdownDocumentProps): React.JSX.Element {
    const parsed = useMarkdownDocument(text);
    const renderCopy = useContext(BlockCopyRendererContext);
    if (!parsed) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
    if (parsed.status === "failed") {
      return (
        <>
          <span>{parsed.reason}</span>
          <pre className="meridian-markdown__source">{text}</pre>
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
  },
);
