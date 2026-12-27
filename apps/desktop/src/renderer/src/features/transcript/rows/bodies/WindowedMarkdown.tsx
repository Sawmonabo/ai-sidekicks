// A long markdown body drawn as a window over its blocks: only the blocks near the conversation's
// viewport are mounted, so the body's elements stay bounded however long it grows. Each drawn
// block sits in flow in a plain wrapper, so it looks and selects exactly as the whole body draws
// it; an empty spacer holds the room of each run of blocks that is not drawn.

import { useMemo } from "react";

import type { MarkdownRenderContext } from "#renderer/components/Markdown/MarkdownNodes.js";
import { useBlockWindow } from "./hooks/useBlockWindow.js";
import { type MarkdownBodyBlocksSnapshot } from "../markdown/body-blocks/snapshot.js";
import { type TranscriptBodyViewport } from "#renderer/components/TranscriptBodyViewport/context.js";
import {
  MARKDOWN_BLOCK_INDEX_ATTRIBUTE,
  MARKDOWN_FINAL_BLOCK_ATTRIBUTE,
} from "../markdown/block-window/markers.js";
import {
  MarkdownBlockIndexContext,
  TableWindowBodyContext,
  type TableWindowBody,
} from "../markdown/table-window/context.js";
import { SettledBlock } from "./SettledBlock.js";
import { VolatileBlock } from "./VolatileBlock.js";

/** What a windowed body is drawn from. */
export interface WindowedMarkdownProps {
  readonly blocks: MarkdownBodyBlocksSnapshot;
  /** The length of the body's text, in characters, which its blocks' offsets count within. */
  readonly bodyTextLength: number;
  readonly contextAt: (index: number) => MarkdownRenderContext;
  /** The viewport the body is drawn in; held for the body's life. */
  readonly viewport: TranscriptBodyViewport;
  /** The row the body belongs to; held for the body's life. */
  readonly rowKey: string;
}

/** A long body, drawn block by block where the reader can see it. */
export function WindowedMarkdown(props: WindowedMarkdownProps): React.JSX.Element {
  const { blocks, contextAt } = props;
  const { viewport } = props;
  const blockWindow = useBlockWindow(blocks, props.bodyTextLength, viewport, props.rowKey);
  const placement = blockWindow.layout;
  const tableBody = useMemo<TableWindowBody>(
    () => ({ viewport, placement }),
    [viewport, placement],
  );
  return (
    <TableWindowBodyContext value={tableBody}>
      <div className="meridian-markdown" ref={blockWindow.attachBody}>
        {blockWindow.rows.map((row) => {
          if (row.kind === "spacer") {
            return <div key={row.key} aria-hidden="true" style={{ height: `${row.heightPx}px` }} />;
          }
          return (
            <div
              key={row.key}
              ref={blockWindow.attachBlock}
              {...{ [MARKDOWN_BLOCK_INDEX_ATTRIBUTE]: row.index }}
              {...(row.isFinal ? { [MARKDOWN_FINAL_BLOCK_ATTRIBUTE]: "" } : {})}
            >
              <MarkdownBlockIndexContext value={row.index}>
                {row.index < blocks.settledCount ? (
                  <SettledBlock
                    nodes={blocks.readBlockTree(row.index).root.children}
                    context={contextAt(row.index)}
                  />
                ) : (
                  <VolatileBlock nodes={blocks.tailNodes} context={contextAt(row.index)} />
                )}
              </MarkdownBlockIndexContext>
            </div>
          );
        })}
      </div>
    </TableWindowBodyContext>
  );
}
