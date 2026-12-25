// The transcript's diff card: one block per changed file, each file's rows in the flow with its own
// cut and footer (`InlineDiffBlock`), and no wrapper or header around the set. Past as many blocks
// as two screens of the flow hold, the rest of the files fold into one footer. Which files are open
// whole is the host's, so a file stays open while its row scrolls out of the window and back. A
// unified patch names neither compared state, so they come from the row
// (`contributions/inline-cards.ts`) and only the unread copy says them.

import "./InlineDiffCard.css";

import { useCallback, useContext, useMemo, useState } from "react";

import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { useWorkspaceOpen } from "#renderer/components/Markdown/hooks/useWorkspaceOpen.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useVisibleFlowHeight } from "#renderer/components/TranscriptBodyViewport/hooks/useVisibleFlowHeight.js";
import { joinIntoPiecesInSlices } from "#renderer/lib/text/pieces.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type {
  DiffInlineCardProps,
  InlineCardPropsByKind,
  PatchMeasurement,
  PatchProjection,
} from "#renderer/registries/inline-cards/registry.js";
import { useDiffBlockOverhead } from "../hooks/useDiffBlockOverhead.js";
import { useDiffRowHeightPx } from "../hooks/useDiffRowHeightPx.js";
import { type DiffModel } from "../model.js";
// Type-only: `patch-parse.ts` calls the diff library, and this card is registered eagerly, so
// a value import would put the parser on the initial import graph.
import type { ComparedStates } from "../patch-parse.js";
import { DiffFlowRowsByFile } from "../rows/flow.js";
import { diffFlowCardText } from "../rows/row-text.js";
import { InlineDiffBlock } from "./InlineDiffBlock.js";
import { OpenInReview } from "./OpenInReview.js";

/** What the diff card is drawn from: the row's registry props and, once read, the diff. */
export interface InlineDiffCardProps {
  readonly card: DiffInlineCardProps | InlineCardPropsByKind["patches"];
  /** The transcript row the card is drawn in, which a block opened whole lays its rows out from. */
  readonly rowKey: string;
  /** The diff to render and which of its files are open; absent until a fetch produces one. */
  readonly diff?: OpenableDiff;
  readonly counts?: PatchProjection["counts"];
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
  const measurement = props.card.kind === "patches" ? props.card.measurement : undefined;
  const visibleHeight = useVisibleFlowHeight(measurement ? null : cardElement);
  const flowHeightPx = measurement?.flowHeightPx ?? visibleHeight;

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
          measurement={measurement}
          counts={props.counts}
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
  readonly measurement: PatchMeasurement | undefined;
  readonly counts: PatchProjection["counts"];
}): React.JSX.Element {
  const { flowHeightPx } = props;
  const workspace = useContext(WorkspaceFiles);
  const openChanges = workspace?.openChanges;
  const { run, refusal } = useWorkspaceOpen(workspace ?? WorkspaceFiles, undefined);
  const { model: diff, openFileIndexes, onOpenFile } = props.diff;
  const canReview = openChanges !== undefined;
  const rowsByFile = useMemo(() => new DiffFlowRowsByFile(diff, canReview), [diff, canReview]);
  const rowHeightPx = useDiffRowHeightPx();
  const view = useOwnerWindow();
  const { measurement, counts } = props;
  const takeText = useCallback(
    (element: HTMLElement, count: number) => {
      if (!measurement || measurement.signal.aborted) return;
      if (rootFontSizePx(view.document) !== measurement.fontSizePx) {
        measurement.fail(new Error("Text size changed during the selection."));
        return;
      }
      const lines = diffFlowCardText(
        element,
        rowsByFile,
        count,
        openFileIndexes,
        measurement.signal,
      );
      try {
        void Promise.resolve(joinIntoPiecesInSlices(lines, view)).then(
          (changes) => measurement.complete({ counts, changes }),
          measurement.fail,
        );
      } catch (error) {
        measurement.fail(error);
      }
    },
    [measurement, counts, rowsByFile, openFileIndexes, view],
  );
  const drawnFileCount = useDiffBlockOverhead(
    props.cardElement,
    rowsByFile,
    flowHeightPx,
    rowHeightPx,
    openFileIndexes,
    measurement ? takeText : undefined,
  );
  const foldedFileCount = diff.files.length - drawnFileCount;

  const visible = diff.files.slice(0, drawnFileCount);
  const block = (fileIndex: number, measuring: boolean): React.JSX.Element => (
    <InlineDiffBlock
      key={fileIndex}
      file={visible[fileIndex]!}
      rowKey={props.rowKey}
      flowRows={rowsByFile.rowsOf(fileIndex)}
      flowHeightPx={flowHeightPx}
      rowHeightPx={rowHeightPx}
      isOpen={!measuring && openFileIndexes.has(fileIndex)}
      measuring={measuring}
      onOpen={() => onOpenFile(fileIndex)}
    />
  );
  return (
    <>
      {visible.map((_file, index) => block(index, measurement !== undefined))}
      {/* A file opened whole has different footer controls. Only its collapsed footprint
          counts toward the fold, even after a remount or a change of text size. */}
      {!measurement && diff.files.length > 1 && openFileIndexes.size > 0 && (
        <div className="meridian-diff-card__samples" inert aria-hidden="true" data-copy-excluded="">
          {visible.map((_file, index) => (openFileIndexes.has(index) ? block(index, true) : null))}
        </div>
      )}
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
