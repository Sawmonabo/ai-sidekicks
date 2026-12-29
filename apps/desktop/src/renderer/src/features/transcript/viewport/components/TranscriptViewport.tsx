// The transcript viewport: the virtualized feed with the history line above its first row, the
// reading anchor's pill or the line a pointer to something gone draws in its place, and the row
// box every row body is mounted in. It only turns `features/transcript/viewport/controller.ts`'s
// snapshot into elements; the caller owns the one binding, so the find walk and the rows read the
// same virtualizer. Markup invariants: one scroll container (a nested scroller would rival the
// chokepoint's `scrollTop`); the sizer and each row's transform are written by the virtualizer
// directly, so no style here sets them; `role="feed"` is declared on the sizer and its article
// children by `VirtualRow`, so the relationship does not rest on whatever a registered row
// renderer draws, and the history line above the sizer is no entry of it. Attention is steered by
// luminance, never motion: the pointer rail fades at the edge. The binding's one
// selection tracker reaches the rows through context, beside what a long markdown body reads to
// draw only the blocks near the reader.

import { useLayoutEffect } from "react";

import { LiveRowTimings } from "./LiveRowTimings.js";
import { EmptyTranscript } from "./EmptyTranscript.js";
import { VirtualRow, type ViewportRowRenderer } from "./VirtualRow.js";
import { JumpToLatest } from "./JumpToLatest.js";
import { type TranscriptViewportBinding } from "../hooks/useTranscriptViewport.js";
import { ViewportSelectionTrackerContext } from "../selection/context.js";
import {
  MissingTargetLine,
  type MissingTargetLineProps,
} from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { DrawnBandContext } from "#renderer/components/TranscriptBodyViewport/context.js";
import { TranscriptBodyViewportProvider } from "#renderer/components/TranscriptBodyViewport/TranscriptBodyViewportProvider.js";

/** Props for `TranscriptViewport`. */
export interface TranscriptViewportProps {
  /**
   * The caller's binding, taken rather than minted: a viewport that built its own would give
   * the feed a second virtualizer, so the find walk and the rows on screen would disagree and
   * `jumpToRow` would scroll one with no element under it.
   */
  readonly binding: TranscriptViewportBinding;
  /** Stable across renders, or the memoized rows re-render with it. */
  readonly renderRow: ViewportRowRenderer;
  /** One growing row may have a newer body while every other key keeps its renderer. */
  readonly continuedRow?:
    | { readonly key: string; readonly render: ViewportRowRenderer }
    | undefined;
  /** Names the feed, and the scroll region holding it, for a screen reader walking the window. */
  readonly feedLabel: string;
  readonly emptyTitle?: string | undefined;
  /**
   * Whether this session's first read has settled. Required so a caller decides: the empty
   * window is a claim about a session, and an inherited default would say it while the read is
   * still in flight.
   */
  readonly firstReadSettled: boolean;
  /**
   * Whether the rows are shown. Until then the viewport is laid out but hidden, out of reach of
   * the keyboard and the accessibility tree, so its rows ask for their faces and measure in them
   * before they are seen.
   */
  readonly isShown: boolean;
  /** A run is still being written, which marks the log busy for a screen reader. */
  readonly hasActiveTurn?: boolean;
  /** A zero-height pointer rail at the viewport edge. */
  readonly askRail?: React.ReactNode;
  /**
   * The head control that walks back into the rows before this window's head, drawn above the
   * first row where the caller has a read to give it. Absent, nothing renders at the head.
   */
  readonly earlierHistoryControl?: React.ReactNode;
  /** A later history page or a run's newer calls can be reached even when the rows fit. */
  readonly hasLaterContent?: () => boolean;
  /**
   * A line drawn after the last row, in the flow, where the rows waiting to be taken stand, such as
   * a refused read of them. Absent, nothing follows the rows.
   */
  readonly tailLine?: React.ReactNode;
  /**
   * The line a pointer to something gone draws, such as `Message not found`, in the place
   * `Jump to latest` takes; absent, that place holds the pill as the reading anchor shows it.
   */
  readonly missingTarget?: MissingTargetLineProps | undefined;
}

/** The scrolling window over one transcript's rows, with its head and tail affordances. */
export function TranscriptViewport(props: TranscriptViewportProps): React.JSX.Element {
  const { binding } = props;
  const { snapshot } = binding;
  const { noteShown } = binding;
  const tracker = binding.selectionTracker;
  // A layout effect, so a landing the same commit asks for knows the viewport is hidden.
  useLayoutEffect(() => {
    noteShown(props.isShown);
  }, [noteShown, props.isShown]);

  const band = (
    <DrawnBandContext value={snapshot.nestedBandScreenHeights}>
      {binding.virtualItems.map((virtualItem) => {
        const row = snapshot.rows[virtualItem.index];
        return row === undefined ? null : (
          <VirtualRow
            key={virtualItem.key}
            rowIndex={virtualItem.index}
            row={row}
            totalRowCount={snapshot.rows.length}
            renderRow={
              props.continuedRow?.key === row.key ? props.continuedRow.render : props.renderRow
            }
            attachRow={binding.attachRow}
            clock={binding.clock}
          />
        );
      })}
    </DrawnBandContext>
  );
  const rows =
    import.meta.env.DEV && import.meta.env.RENDERER_VITE_TRANSCRIPT_TIMINGS === "1" ? (
      <LiveRowTimings active={props.isShown && props.hasActiveTurn === true}>{band}</LiveRowTimings>
    ) : (
      band
    );
  return (
    <ViewportSelectionTrackerContext value={tracker}>
      <TranscriptBodyViewportProvider
        scrollController={binding.scrollController}
        rowStartPx={binding.rowStartPx}
        rowEndPx={binding.rowEndPx}
        holdsPlaceInsideRow={binding.holdsPlaceInsideRow}
        selection={tracker}
      >
        <div
          className={
            props.isShown
              ? "meridian-transcript-viewport"
              : "meridian-transcript-viewport meridian-transcript-viewport--hidden"
          }
        >
          <div
            className="meridian-transcript-viewport__scroll-container"
            ref={binding.attachScrollContainer}
            // Focusable so the log is reachable and scrollable from the keyboard, and so a region
            // with a name, which is what a screen reader announces when the focus lands on it.
            tabIndex={0}
            role="region"
            aria-label={props.feedLabel}
          >
            {props.askRail}
            {/*
             * In the flow, above the rows: the virtualizer counts its height as the space before
             * the list, and the viewport holds the reader's row when that height changes.
             */}
            {props.earlierHistoryControl === undefined ? null : (
              <div className="meridian-transcript-viewport__head" ref={binding.attachHead}>
                {props.earlierHistoryControl}
              </div>
            )}
            <div
              className="meridian-transcript-viewport__sizer"
              ref={binding.attachSizer}
              // The feed role is claimed only while there are rows, since `feed` requires owned
              // articles (`VirtualRow`'s half) and an empty one is invalid, which is worse for a
              // screen reader than none. The label and busy state go with it. On the row box
              // rather than the scroll container, so the history line above it is no feed entry.
              {...(snapshot.rows.length === 0
                ? { role: "presentation" }
                : {
                    role: "feed",
                    "aria-label": props.feedLabel,
                    "aria-busy": props.hasActiveTurn ?? false,
                  })}
            >
              {/* Its own value, so a moving band draws again only the windows that read it. */}
              {rows}
            </div>
            {props.tailLine}
            {/*
             * Empty only once the first read has landed: while it is in flight the feed draws its
             * loading line, and a second element would talk over it.
             */}
            {snapshot.rows.length === 0 && props.firstReadSettled ? (
              <EmptyTranscript title={props.emptyTitle} />
            ) : null}
          </div>
          {props.missingTarget === undefined ? (
            <JumpToLatest
              snapshot={snapshot}
              hasLaterContent={props.hasLaterContent}
              onJumpToTail={binding.jumpToTail}
            />
          ) : (
            <div className="meridian-transcript-viewport__tail">
              <MissingTargetLine {...props.missingTarget} />
            </div>
          )}
        </div>
      </TranscriptBodyViewportProvider>
    </ViewportSelectionTrackerContext>
  );
}
