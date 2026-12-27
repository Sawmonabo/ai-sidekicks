// Mounts the markdown pipeline for one body: its blocks as the parser cuts them, two-pass
// definition resolution and footnote registration. Pass one reads each block that could define a
// footnote or a link alone, once, as it settles; pass two parses each block against the whole
// body's definitions, so `cite[^1]` in one block references `[^1]: ...` in another, and the
// settled blocks are drawn once those trees can be read.
// The published text arrives as a prop rather than a reveal-engine subscription, so a settled
// message, which has no reveal stream, renders through the same path: a handle over a lane's text
// or over a settled string, read in ranges and never held whole. A long body inside a
// transcript viewport is drawn as a window over its blocks, any other whole; a long table in
// either, inside a viewport, is drawn as a window over its rows.

import { useContext } from "react";

import { type MarkdownTableOffer } from "#renderer/components/Markdown/table-offer.js";
import { type PublishedText } from "#renderer/lib/text/published.js";
import { Footnotes } from "../markdown/footnotes/Footnotes.js";
import type { MarkdownRenderContext } from "#renderer/components/Markdown/MarkdownNodes.js";
import { type FootnoteRegistry } from "../markdown/footnotes/registry.js";
import { type MarkdownBodyBlocks } from "../markdown/body-blocks/reader.js";
import { type MarkdownBodyBlocksSnapshot } from "../markdown/body-blocks/snapshot.js";
import {
  TranscriptBodyViewportContext,
  type TranscriptBodyViewport,
} from "#renderer/components/TranscriptBodyViewport/context.js";
import {
  MarkdownBlockIndexContext,
  TableWindowBodyContext,
} from "../markdown/table-window/context.js";
import { useFlowBodyPlacement } from "./hooks/useFlowBodyPlacement.js";
import { useFirstDrawReport } from "./hooks/useFirstDrawReport.js";
import { useFootnoteDefinitionRegistration } from "./hooks/useFootnoteDefinitionRegistration.js";
import { useMarkdownBodyBlocks } from "./hooks/useMarkdownBodyBlocks.js";
import { useMarkdownRenderContexts } from "./hooks/useMarkdownRenderContexts.js";
import { useArrivingProse } from "./hooks/useArrivingProse.js";
import { SettledBlock } from "./SettledBlock.js";
import { VolatileBlock } from "./VolatileBlock.js";
import { WindowedMarkdown } from "./WindowedMarkdown.js";
import { WindowedTable } from "./WindowedTable.js";

/** What one markdown body is drawn from. */
export interface StreamingMarkdownProps {
  /**
   * The text the reveal engine has published for this body, cumulative, through its handle. Never
   * the raw source: the reveal gate decides what is safe to show, and an incomplete construct
   * must not mount.
   */
  readonly publishedText: PublishedText;
  /** The row this body belongs to: the footnote registry's first key half. */
  readonly sourceId: string;
  /** Where this message's footnote definitions are recorded. */
  readonly footnotes: FootnoteRegistry;
  /**
   * Whether the body is finished. A finished body has no volatile tail, so math typesets and
   * highlighting runs; a streaming tail stays volatile even at a block boundary, since the next
   * character can change what it means.
   */
  readonly isComplete: boolean;
  /**
   * Whether code and diagram blocks carry their own copies: an agent's reply does, a person's does
   * not.
   */
  readonly offersBlockCopy: boolean;
  readonly isReasoning?: boolean;
  readonly isUserMessage?: boolean;
  readonly fileMentions?: MarkdownRenderContext["fileMentions"];
  /** The body's blocks as its row's preparation reads them, read here with the same text. */
  readonly bodyBlocks: MarkdownBodyBlocks;
}

/**
 * The length from which a body is drawn as a window over its blocks, in characters. Measured, a
 * reply drawn whole holds about 59 elements per thousand characters and a windowed one 100 to 150
 * however long it is, so from 8 KB, some 480 elements, the window draws under a third of them. A
 * shorter body is drawn whole, where the window would spare too little to be worth its wrappers.
 */
const WINDOWED_BODY_MIN_CHARACTERS = 8_192;

/** Renders a markdown body incrementally: settled blocks memoized, the tail parsed per frame. */
export function StreamingMarkdown(props: StreamingMarkdownProps): React.JSX.Element {
  const blocks = useMarkdownBodyBlocks(props.publishedText, props.isComplete, props.bodyBlocks);
  // An effect, not a render, so no render mutates a registry that two cards share.
  useFootnoteDefinitionRegistration(blocks, props.footnotes, props.sourceId);
  const viewport = useContext(TranscriptBodyViewportContext);
  const isWindowed =
    viewport !== undefined && props.publishedText.length >= WINDOWED_BODY_MIN_CHARACTERS;
  const contexts = useMarkdownRenderContexts(
    blocks.definedFootnoteIdentifiers,
    blocks.linkAddresses,
    props.isComplete,
    props.offersBlockCopy,
    viewport === undefined ? undefined : renderWindowedTable,
    props.isReasoning === true,
    props.isUserMessage === true,
    props.fileMentions,
  );
  const contextAt = useArrivingProse(blocks, props.publishedText, props.isComplete, contexts);
  useFirstDrawReport(blocks.settledCount > 0 || (blocks.tailNodes?.length ?? 0) > 0);

  const body = isWindowed ? (
    <WindowedMarkdown
      key={blocks.generation}
      blocks={blocks}
      bodyTextLength={props.publishedText.length}
      contextAt={contextAt}
      viewport={viewport}
      rowKey={props.sourceId}
    />
  ) : (
    <WholeMarkdown
      blocks={blocks}
      bodyTextLength={props.publishedText.length}
      contextAt={contextAt}
      viewport={viewport}
      rowKey={props.sourceId}
    />
  );
  // Always keep the same parent while the first definition arrives, preserving selections.
  return props.isReasoning ? (
    body
  ) : (
    <Footnotes sourceId={props.sourceId} registry={props.footnotes} context={contexts.settled}>
      {body}
    </Footnotes>
  );
}

/**
 * A body drawn whole, every block in flow; inside a viewport its long tables window their rows
 * from the body's placement, which only a body drawn whole holds.
 */
function WholeMarkdown(props: {
  readonly blocks: MarkdownBodyBlocksSnapshot;
  readonly bodyTextLength: number;
  readonly contextAt: (index: number) => MarkdownRenderContext;
  readonly viewport: TranscriptBodyViewport | undefined;
  readonly rowKey: string;
}): React.JSX.Element {
  const { blocks, contextAt } = props;
  const flowTableBody = useFlowBodyPlacement(
    props.viewport,
    props.rowKey,
    blocks,
    props.bodyTextLength,
  );
  const wholeBody = (
    <div className="meridian-markdown" ref={flowTableBody?.attachBody}>
      {Array.from({ length: blocks.settledCount }, (_, index) => (
        <MarkdownBlockIndexContext key={blocks.records.reactKeyAt(index)} value={index}>
          <SettledBlock
            nodes={blocks.readBlockTree(index).root.children}
            context={contextAt(index)}
          />
        </MarkdownBlockIndexContext>
      ))}
      {blocks.volatileTail === "" ? null : (
        <MarkdownBlockIndexContext value={blocks.settledCount}>
          <VolatileBlock nodes={blocks.tailNodes} context={contextAt(blocks.settledCount)} />
        </MarkdownBlockIndexContext>
      )}
    </div>
  );
  return flowTableBody === undefined ? (
    wholeBody
  ) : (
    <TableWindowBodyContext value={flowTableBody.tableBody}>{wholeBody}</TableWindowBodyContext>
  );
}

/** A table in a transcript viewport's body, which windows its rows once it is long. */
function renderWindowedTable(offer: MarkdownTableOffer): React.JSX.Element {
  return <WindowedTable offer={offer} />;
}
