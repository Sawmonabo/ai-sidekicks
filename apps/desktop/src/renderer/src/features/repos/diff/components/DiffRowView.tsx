import { memo, useEffect, useLayoutEffect } from "react";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { pageKey, type GapPages, type GapPage, type GapRange } from "../gap-pages.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { diffFileChangeNotes, diffFileUnshownReason, type DiffViewMode } from "../model.js";
import type { DiffGapRow, DiffRow } from "../rows/model.js";
import type { DiffRowIndex } from "../rows/flat-index.js";
import type { IntralineSegmentCache } from "../intraline/segment-cache.js";
import type { DiffSyntax } from "../syntax.js";
import type { ReviewAnnotations } from "../review.js";
import type { useLineNotes } from "../hooks/useLineNotes.js";
import { useIntralineLanding } from "../hooks/useIntralineLanding.js";
import { LineNotes } from "./LineNotes.js";
import { DiffFileHeader } from "./DiffFileHeader.js";
import { DiffSplitCell } from "./DiffSplitCell.js";
import { DiffGutter } from "./DiffGutter.js";
import { DiffLineText } from "./DiffLineText.js";
import { DiffStepMark } from "./DiffStepMark.js";
import { diffFlowLineNumber } from "../rows/flow.js";
import {
  DIFF_NO_NEWLINE_AT_END_LABEL,
  DIFF_SKIPPED_LINES_LABEL,
  DIFF_SKIPPED_LINES_MARK,
  diffFileCountLabels,
} from "../rows/row-text.js";

/**
 * How a row is drawn, and what that look needs. Review's rows carry both sides' numbers and a gap
 * a person can open; the conversation's flow draws one gutter of the new file's numbers, a sign
 * cell, and a quiet separator where lines are skipped, which nothing opens.
 */
export type DiffRowLook =
  | {
      readonly look: "review";
      readonly review?: ReviewAnnotations | undefined;
      readonly editor?: ReturnType<typeof useLineNotes> | undefined;
      readonly folded?: boolean | undefined;
      readonly toggleFile?: ((path: string) => void) | undefined;
      readonly highlighted?: boolean;
      /** Reveal one more band of this row's gap. Only a `gap` row calls it. */
      readonly onExpandGap: (row: DiffGapRow, direction: "up" | "down", count: number) => void;
      readonly pages: GapPages | undefined;
      readonly screen: number;
      readonly windowStart: number;
      readonly announceGap: boolean;
      readonly onDraftVisible?: ((visible: boolean) => void) | undefined;
      readonly onContextReady: (row: number, parts: number) => void;
      readonly reload?: (() => void) | undefined;
      /** Figures each line-number column of this row's file is wide. */
      readonly gutterDigitCount: number;
    }
  | { readonly look: "flow" };

/** What one diff row is drawn from. */
export type DiffRowViewProps = DiffRowFacts & DiffRowLook;

/** What every diff row is drawn from, whatever its look. */
export interface DiffRowFacts {
  readonly rowIndex: number;
  readonly row: DiffRow;
  readonly index: DiffRowIndex;
  /**
   * Where this row's word-level segmentation comes from. Held per model, not per index, so a
   * gap expansion keeps everything already computed.
   */
  readonly intraline: IntralineSegmentCache | undefined;
  readonly syntax: DiffSyntax | undefined;
  readonly viewMode: DiffViewMode;
  /**
   * The virtualizer's measurement callback, where a window draws the row: each row reports its
   * own height so offsets stay true under wrapped lines. Stable for the virtualizer's life, so
   * the memo holds. Absent where every row is drawn in the flow.
   */
  readonly rowElementRef?: (element: HTMLDivElement | null) => void;
}

/** One diff row, memoized so a scroll re-renders only the rows that entered a window. */
export const DiffRowView: React.MemoExoticComponent<
  (props: DiffRowViewProps) => React.JSX.Element
> = memo(function DiffRowView(props: DiffRowViewProps): React.JSX.Element {
  const { row, index, rowIndex } = props;
  // A long pair's marks land after the row first draws; reading the landing re-renders this row
  // alone when they do.
  const marks = props.intraline;
  useIntralineLanding(marks, row);
  // Only Review measures individual rows. The flow's outer transcript row owns this index.
  const rowProps: RowElementProps = {
    role: "row",
    "aria-rowindex": rowIndex + 1,
    "data-index": props.look === "review" ? rowIndex - props.windowStart : undefined,
    ref: props.rowElementRef,
  } as const;

  if (row.kind === "file-header") {
    const file = index.model.files[row.fileIndex];
    // In the flow, files without lines carry notes beneath their headers. Multi-file patches
    // keep the counts beside each name to distinguish them from the call's totals.
    const counts = props.look === "flow" && file ? diffFileCountLabels(file) : undefined;
    const changeNotes =
      file === undefined || props.look === "flow" ? "" : diffFileChangeNotes(file, "header");
    return (
      <div {...rowProps} className="meridian-diff__row meridian-diff__row--file">
        <span className="meridian-diff__file-path" role="cell">
          {file && props.look === "review" && props.toggleFile ? (
            <DiffFileHeader
              file={file}
              changeNotes={changeNotes}
              reload={props.review?.reload}
              line={props.review?.target?.path === file.path ? props.review.target.line : undefined}
              folded={props.folded === true}
              toggle={() => props.toggleFile?.(file.path)}
            />
          ) : (
            <>
              <Glyph name="diff" size={GLYPH_SIZE_ROW} />
              {props.look === "flow" ? (
                <span className="meridian-diff__flow-path">{file?.path ?? ""}</span>
              ) : (
                (file?.path ?? "")
              )}
              {counts ? (
                <span className="meridian-repos-flow__counts">
                  {" "}
                  <span>{counts.insertions}</span> <span>{counts.deletions}</span>
                </span>
              ) : null}
            </>
          )}
          {file?.stepName === undefined ? null : <DiffStepMark stepName={file.stepName} />}
          {changeNotes && (
            <HoverLabel text={changeNotes} textRole="visible-text">
              <span className="meridian-diff__file-change">{changeNotes}</span>
            </HoverLabel>
          )}
        </span>
      </div>
    );
  }

  if (row.kind === "unshown-reason") {
    const file = index.model.files[row.fileIndex];
    return (
      <div {...rowProps} className="meridian-diff__row meridian-diff__row--unshown">
        <span role="cell">
          {row.words ?? (file === undefined ? "" : diffFileUnshownReason(file))}
        </span>
      </div>
    );
  }

  if (row.kind === "hunk-header") return <FlowSeparatorRow rowProps={rowProps} />;

  if (row.kind === "probe" || row.kind === "context") {
    if (props.look === "flow" || !props.pages) return <FlowSeparatorRow rowProps={rowProps} />;
    const file = index.model.files[row.fileIndex];
    if (!file) return <FlowSeparatorRow rowProps={rowProps} />;
    const range = {
      file,
      checkout: index.model.checkout,
      ...(row.kind === "context" ? row : { first: 1, count: 0, head: 1, base: 1, piece: 0 }),
    };
    return <ContextRow facts={props} pages={props.pages} range={range} rowProps={rowProps} />;
  }

  if (row.kind === "gap") {
    if (props.look === "flow" || (!props.pages && index.model.files[row.fileIndex]?.gap)) {
      return <FlowSeparatorRow rowProps={rowProps} />;
    }
    const { onExpandGap, screen } = props;
    const count = formatCount(row.hiddenLineCount);
    const hidden = `${count} hidden ${row.hiddenLineCount === 1 ? "line" : "lines"}`;
    const whole = row.hiddenLineCount <= screen;
    return (
      <div {...rowProps} className="meridian-diff__row meridian-diff__row--gap">
        <span role="cell">
          {whole ? (
            <button
              type="button"
              className="meridian-diff__gap-button"
              onClick={() => onExpandGap(row, row.edge === "foot" ? "down" : "up", screen)}
            >
              Expand {hidden}
            </button>
          ) : (
            <>
              {row.edge !== "foot" && (
                <button
                  type="button"
                  className="meridian-diff__gap-button"
                  aria-label={`Show ${formatCount(screen)} lines above`}
                  onClick={() => onExpandGap(row, "up", screen)}
                >
                  <Glyph name="arrow-up" size={GLYPH_SIZE_ROW} />
                </button>
              )}
              {row.edge !== "top" && (
                <button
                  type="button"
                  className="meridian-diff__gap-button"
                  aria-label={`Show ${formatCount(screen)} lines below`}
                  data-down=""
                  onClick={() => onExpandGap(row, "down", screen)}
                >
                  <Glyph name="arrow-up" size={GLYPH_SIZE_ROW} />
                </button>
              )}
              {hidden}
            </>
          )}
        </span>
      </div>
    );
  }

  const line = index.lineFor(row);
  const reading = marks?.readingFor(row, row.lineIndex) ?? line;
  const split = props.viewMode === "split";
  const ending = (split ? row.missingNewline : line.noNewlineAtEnd) && (
    <span
      className="meridian-diff__no-newline"
      role="cell"
      aria-colspan={split ? 2 : undefined}
      data-side={row.missingNewline}
    >
      {row.missingNewline === "base" || row.missingNewline === "head" ? (
        <span className="meridian-visually-hidden" data-copy-excluded="">
          {row.missingNewline === "base" ? "Removed line. " : "Added line. "}
        </span>
      ) : null}
      {DIFF_NO_NEWLINE_AT_END_LABEL}
    </span>
  );
  if (props.look === "flow") {
    const lineNumber = diffFlowLineNumber(line);
    return (
      <div {...rowProps} className="meridian-diff__row meridian-diff__row--line">
        <span
          className={`meridian-diff__side meridian-diff__side--flow meridian-diff__side--${line.kind}`}
          role="cell"
        >
          <span className="meridian-diff__flow-gutter" data-copy-excluded="">
            {lineNumber === undefined ? "" : String(lineNumber)}
          </span>
          <DiffLineText line={line} reading={reading} row={row} syntax={props.syntax} />
        </span>
        {ending}
      </div>
    );
  }
  // The file's gutter width, which the columns' sheet reads; both halves of a split row take it.
  const gutterStyle = {
    "--meridian-diff-gutter-digits": String(props.gutterDigitCount),
  } as React.CSSProperties;
  const file = index.model.files[row.fileIndex];
  const annotations = file && props.review && props.editor && (
    <LineNotes
      file={file}
      review={props.review}
      editor={props.editor}
      onDraftVisible={props.onDraftVisible}
      line={line}
      paired={index.pairedLineFor(row)}
      split={split}
    />
  );
  if (split) {
    // The flattening paired the row: a deletion fills the base side and carries its paired
    // insertion, if any, on the head side; an unpaired insertion fills the head alone; context
    // fills both. So the two cells can carry different text, which split view exists to show.
    const pairedLine = index.pairedLineFor(row);
    // The head cell of a paired deletion draws the insertion, so it takes that line's own
    // reading from the same cache.
    const pairedReading =
      pairedLine === undefined || row.pairedLineIndex === undefined
        ? undefined
        : (marks?.readingFor(row, row.pairedLineIndex) ?? pairedLine);
    return (
      <div
        {...rowProps}
        className="meridian-diff__row meridian-diff__row--line"
        data-highlight={props.highlighted}
        style={gutterStyle}
      >
        <DiffSplitCell
          line={line.kind === "insert" ? undefined : line}
          reading={reading}
          row={row}
          syntax={props.syntax}
          side="base"
        />
        <DiffSplitCell
          line={line.kind === "delete" ? pairedLine : line}
          reading={line.kind === "delete" ? pairedReading : reading}
          row={row}
          syntax={props.syntax}
          side="head"
        />
        {ending}
        {annotations}
      </div>
    );
  }

  return (
    <div
      {...rowProps}
      className="meridian-diff__row meridian-diff__row--line"
      data-highlight={props.highlighted}
      style={gutterStyle}
    >
      {/* One cell, not three: `role="row"` admits only cells, and the gutters belong to the
          line. */}
      <span
        className={[
          "meridian-diff__side",
          "meridian-diff__side--unified",
          `meridian-diff__side--${line.kind}`,
        ].join(" ")}
        role="cell"
      >
        <DiffGutter line={line} side="base" />
        <DiffGutter line={line} side="head" />
        <DiffLineText line={line} reading={reading} row={row} syntax={props.syntax} />
      </span>
      {ending}
      {annotations}
    </div>
  );
});

/** Every visible line subscribes to one shared page. Only its first visible row
 * draws the shared failure, and a retry replaces the whole page together. */
function ContextRow({
  facts,
  pages,
  range,
  rowProps,
}: {
  readonly facts: DiffRowFacts & Extract<DiffRowLook, { look: "review" }>;
  readonly pages: GapPages;
  readonly range: GapRange;
  readonly rowProps: RowElementProps;
}): React.JSX.Element {
  const key = pageKey(range);
  const clock = useBridgeClock();
  const { value, publish } = useSubjectScopedState<GapPage>(pages, key, () => ({
    status: "loading",
  }));
  useEffect(() => pages.watch(range, publish), [pages, key, publish]);
  const { onContextReady, rowIndex } = facts;
  useLayoutEffect(() => {
    if (value.status === "loaded" && range.count > 0)
      onContextReady(rowIndex, value.pieces.get(range.head) ?? 1);
  }, [value, rowIndex, onContextReady, range.head, range.count]);
  if (value.status === "loaded" && range.count > 0) {
    return (
      <DiffRowView
        {...facts}
        editor={range.piece ? undefined : facts.editor}
        index={value.index}
        syntax={value.syntax}
        intraline={undefined}
        row={{
          kind: "line",
          source: "preceding-context",
          fileIndex: 0,
          hunkIndex: 0,
          lineIndex: range.head - range.first,
        }}
      />
    );
  }
  const reload = facts.reload;
  const stale = value.status === "stale";
  return (
    <div {...rowProps} className="meridian-diff__row meridian-diff__row--gap">
      <span role="cell">
        {facts.announceGap && value.status === "loading" && (
          <LoadingNotice clock={clock} placement="inline" title="Loading lines…" />
        )}
        {facts.announceGap && "words" in value && (
          <>
            {value.words}
            {stale && reload ? (
              <button type="button" className="meridian-clickable-word" onClick={reload}>
                Reload
              </button>
            ) : (
              value.status === "failed" && <TryAgainButton onPress={() => pages.retry(range)} />
            )}
          </>
        )}
      </span>
    </div>
  );
}

/** What every row element carries: its role, its place among the rows, and its measurement. */
interface RowElementProps {
  readonly role: "row";
  readonly "aria-rowindex": number;
  readonly "data-index": number | undefined;
  readonly ref: ((element: HTMLDivElement | null) => void) | undefined;
}

/**
 * The flow's quiet separator where the file's lines are skipped: no number, no wash and nothing to
 * press, and never the hunk's own `@@` spelling.
 */
function FlowSeparatorRow(props: { readonly rowProps: RowElementProps }): React.JSX.Element {
  return (
    <div {...props.rowProps} className="meridian-diff__row">
      <span className="meridian-diff__separator" role="cell">
        <span aria-hidden="true">{DIFF_SKIPPED_LINES_MARK}</span>
        <span className="meridian-visually-hidden" data-copy-excluded="">
          {DIFF_SKIPPED_LINES_LABEL}
        </span>
      </span>
    </div>
  );
}
