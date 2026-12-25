// The transcript's diff card: one block per changed file, each file's rows in the flow with its own
// cut and footer (`InlineDiffBlock`), and no wrapper or header around the set. Past as many blocks
// as two screens of the flow hold, the rest of the files fold into one footer. Which files are open
// whole is the host's, so a file stays open while its row scrolls out of the window and back. A
// unified patch names neither compared state, so they come from the row
// (`contributions/inline-cards.ts`) and only the unread copy says them.

import "./InlineDiffCard.css";

import { useContext, useMemo, useState } from "react";

import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { useWorkspaceOpen } from "#renderer/components/Markdown/hooks/useWorkspaceOpen.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useVisibleFlowHeight } from "#renderer/components/TranscriptBodyViewport/hooks/useVisibleFlowHeight.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type {
  DiffInlineCardProps,
  InlineCardPropsByKind,
} from "#renderer/registries/inline-cards/registry.js";
import { useDiffBlockOverhead } from "../hooks/useDiffBlockOverhead.js";
import { useDiffRowHeightPx } from "../hooks/useDiffRowHeightPx.js";
import { type DiffModel } from "../model.js";
// Type-only: `patch-parse.ts` calls the diff library, and this card is registered eagerly, so
// a value import would put the parser on the initial import graph.
import type { ComparedStates } from "../patch-parse.js";
import { DiffFlowRowsByFile } from "../rows/flow.js";
import { InlineDiffBlock } from "./InlineDiffBlock.js";
import { OpenInReview } from "./OpenInReview.js";

/** What the diff card is drawn from: the row's registry props and, once read, the diff. */
export interface InlineDiffCardProps {
  readonly card: DiffInlineCardProps | InlineCardPropsByKind["patches"];
  /** The transcript row the card is drawn in, which a block opened whole lays its rows out from. */
  readonly rowKey: string;
  /** The diff to render and which of its files are open; absent until a fetch produces one. */
  readonly diff?: OpenableDiff;
}

/** A read diff and which of its files are open whole, both held by the card's host. */
export interface OpenableDiff {
  readonly model: DiffModel;
  /** The files open whole, by their position in `model.files`. */
  readonly openFileIndexes: ReadonlySet<number>;
  /** Open one file whole, by its position, as its `Show all` asks; nothing closes it again. */
  readonly onOpenFile: (fileIndex: number) => void;
}

/** A transcript row's diff card: each file's rows in the flow, the rest folded past two screens. */
export function InlineDiffCard(props: InlineDiffCardProps): React.JSX.Element {
  const [cardElement, setCardElement] = useState<HTMLDivElement | null>(null);
  const flowHeightPx = useVisibleFlowHeight(cardElement);

  return (
    <div className="meridian-diff-card" ref={setCardElement}>
      {props.diff === undefined ? (
        <Nothing
          kind="not-checked"
          placement="block"
          title="This diff has not been read"
          detail={unreadDiffDetail(
            props.card.kind === "diff" ? comparedStatesOf(props.card) : undefined,
          )}
        />
      ) : flowHeightPx === undefined ? null : (
        <InlineDiffBlocks
          diff={props.diff}
          rowKey={props.rowKey}
          flowHeightPx={flowHeightPx}
          cardElement={cardElement}
        />
      )}
    </div>
  );
}

/**
 * One block per changed file, keyed by position so two files of one path each keep their own, up
 * to as many as two screens of the flow hold; the files past them fold into one footer.
 */
function InlineDiffBlocks(props: {
  readonly diff: OpenableDiff;
  readonly rowKey: string;
  readonly flowHeightPx: number;
  readonly cardElement: HTMLElement | null;
}): React.JSX.Element {
  const { flowHeightPx } = props;
  const workspace = useContext(WorkspaceFiles);
  const openChanges = workspace?.openChanges;
  const { run, refusal } = useWorkspaceOpen(workspace ?? WorkspaceFiles, undefined);
  const { model: diff, openFileIndexes, onOpenFile } = props.diff;
  const canReview = openChanges !== undefined;
  const rowsByFile = useMemo(() => new DiffFlowRowsByFile(diff, canReview), [diff, canReview]);
  const rowHeightPx = useDiffRowHeightPx();
  const drawnFileCount = useDiffBlockOverhead(
    props.cardElement,
    rowsByFile,
    flowHeightPx,
    rowHeightPx,
    openFileIndexes,
  );
  const foldedFileCount = diff.files.length - drawnFileCount;

  return (
    <>
      {diff.files.slice(0, drawnFileCount).map((file, fileIndex) => (
        <InlineDiffBlock
          key={fileIndex}
          file={file}
          rowKey={props.rowKey}
          flowRows={rowsByFile.rowsOf(fileIndex)}
          flowHeightPx={flowHeightPx}
          rowHeightPx={rowHeightPx}
          isOpen={openFileIndexes.has(fileIndex)}
          onOpen={() => {
            onOpenFile(fileIndex);
          }}
        />
      ))}
      {foldedFileCount === 0 ? null : (
        <div className="meridian-diff-card__fold" data-copy-excluded="">
          <span>{`${formatCount(foldedFileCount)} more ${foldedFileCount === 1 ? "file" : "files"} changed`}</span>
          <span aria-hidden="true">·</span>
          <span>{`${formatCount(diff.files.length)} total`}</span>
          {openChanges ? <OpenInReview onOpen={() => run(openChanges)} hasSeparator /> : null}
          {refusal && <InlineRefusal {...refusal} />}
        </div>
      )}
    </>
  );
}

/**
 * The comparison the row named, or `undefined` unless it named both states: half a comparison
 * names no diff, so a base with no head answers the same as no base.
 */
function comparedStatesOf(card: DiffInlineCardProps): ComparedStates | undefined {
  const { baseRef, headRef } = card;
  if (baseRef === undefined || headRef === undefined) {
    return undefined;
  }
  return { baseRef, headRef };
}

/** What the empty state says about a comparison the row named but nothing has read. */
function unreadDiffDetail(comparedStates: ComparedStates | undefined): string {
  if (comparedStates === undefined) {
    return "The diff is named on the turn that produced it, and its lines have not been read.";
  }
  return (
    `This turn compared ${comparedStates.baseRef} to ` +
    `${comparedStates.headRef}, and the lines of that comparison ` +
    "have not been read."
  );
}
