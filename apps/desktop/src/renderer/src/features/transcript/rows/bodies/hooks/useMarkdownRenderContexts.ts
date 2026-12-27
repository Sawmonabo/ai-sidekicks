import { useMemo } from "react";

import { type MarkdownRenderContext } from "#renderer/components/Markdown/MarkdownNodes.js";
import { type MarkdownTableOffer } from "#renderer/components/Markdown/table-offer.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { ProsePicture } from "../ProsePicture.js";
import { renderBlockCopy } from "../BlockCopy.js";

/** The two contexts a body's blocks are drawn in. */
export interface MarkdownRenderContexts {
  /** A settled block's: it is final, so math typesets and code is highlighted. */
  readonly settled: MarkdownRenderContext;
  /** The tail's: final only once the body is. */
  readonly volatile: MarkdownRenderContext;
}

/**
 * One body's render contexts, the same objects while the body's identifiers, completeness, copy
 * offer and table drawing hold, so a frame that changed none of them re-renders no settled block.
 */
export function useMarkdownRenderContexts(
  definedFootnoteIdentifiers: ReadonlySet<string>,
  linkAddresses: ReadonlyMap<string, string>,
  isComplete: boolean,
  offersBlockCopy: boolean,
  renderTable: ((offer: MarkdownTableOffer) => React.ReactNode) | undefined,
  isReasoning = false,
  isUserMessage = false,
  fileMentions?: MarkdownRenderContext["fileMentions"],
): MarkdownRenderContexts {
  const codeSpanReader = useCodeSpanReader();
  const renderCopy = offersBlockCopy ? renderBlockCopy : undefined;
  const settled = useMemo<MarkdownRenderContext>(
    () => ({
      isReasoning,
      isLinkLabel: isUserMessage,
      fileMentions,
      picture: ProsePicture,
      isSettled: true,
      definedFootnoteIdentifiers,
      linkAddresses,
      codeSpanReader,
      renderCopy,
      renderTable,
    }),
    [
      isReasoning,
      isUserMessage,
      fileMentions,
      definedFootnoteIdentifiers,
      linkAddresses,
      codeSpanReader,
      renderCopy,
      renderTable,
    ],
  );
  const volatile = useMemo<MarkdownRenderContext>(
    () => ({
      isReasoning,
      isLinkLabel: isUserMessage,
      fileMentions,
      picture: ProsePicture,
      isSettled: isComplete,
      definedFootnoteIdentifiers,
      linkAddresses,
      codeSpanReader,
      renderCopy,
      renderTable,
    }),
    [
      isComplete,
      isReasoning,
      isUserMessage,
      fileMentions,
      definedFootnoteIdentifiers,
      linkAddresses,
      codeSpanReader,
      renderCopy,
      renderTable,
    ],
  );
  return useMemo(() => ({ settled, volatile }), [settled, volatile]);
}
