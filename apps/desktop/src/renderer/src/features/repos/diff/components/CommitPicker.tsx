import "./CommitPicker.css";
import { useLayoutEffect, useRef, useState } from "react";
import type { VirtualItem } from "@tanstack/react-virtual";
import type { GitDiffRange } from "@ai-sidekicks/contracts/repo/git-reads";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import type { RowWindow } from "#renderer/hooks/useRowWindow.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { writeScrollOffset } from "#renderer/lib/scroll/chokepoint.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import type { ReviewCommit, ReviewCommits } from "#renderer/store/session/composer-requests.js";
import { useRowBand } from "../hooks/useRowBand.js";
import { DIFF_FLOW_STEP_ROWS } from "../measures.js";

/** Selecting the subject narrows the comparison. The short id only copies the full id. */
export function CommitPicker({
  picked,
  range,
  change,
  ...list
}: List & {
  readonly picked: ReviewCommit | undefined;
  readonly range: GitDiffRange | undefined;
  readonly change: (commit?: ReviewCommit) => void;
}): React.JSX.Element {
  const menu = useRef<HTMLDetailsElement>(null);
  const [open, setOpen] = useState(false);
  function pick(commit?: ReviewCommit): void {
    if (menu.current) menu.current.open = false;
    change(commit);
  }
  return (
    <details
      className="meridian-commit-picker"
      ref={menu}
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>
        {range
          ? `${range.baseCommitId.slice(0, 8)}…${range.headCommitId.slice(0, 8)}`
          : picked
            ? `${picked.shortId} ${picked.subject}`
            : (list.selected ?? "All commits")}
      </summary>
      <button
        type="button"
        className="meridian-clickable-word"
        aria-pressed={!list.selected && !range}
        onClick={() => pick()}
      >
        All commits
      </button>
      {open && <CommitRows {...list} pick={pick} />}
    </details>
  );
}

interface List {
  readonly commits: ReviewCommits;
  readonly selected: ReviewCommit["commitId"] | undefined;
  readonly retry: () => void;
}

interface Choices extends List {
  readonly pick: (commit: ReviewCommit) => void;
}

function CommitRows(props: Choices): React.JSX.Element {
  const { commits } = props;
  const scroller = useRef<HTMLDivElement>(null);
  const scrollbar = useDrawOverlayScrollbar(scroller, { isEnabled: true });
  const { virtualizer, start, advance, jump } = useRowBand(commits, commits.count, 0, scroller);
  useLayoutEffect(() => advance(() => undefined));
  // A page stays mounted while any of its rows are in view. A shift in the measured
  // band keeps the same absolute keys and never rereads an overlapping page.
  const pages = new Map<number, VirtualItem[]>();
  for (const item of virtualizer.getVirtualItems()) {
    const first = Math.floor((start + item.index) / DIFF_FLOW_STEP_ROWS) * DIFF_FLOW_STEP_ROWS;
    const group = pages.get(first);
    if (group) group.push(item);
    else pages.set(first, [item]);
  }
  return (
    <div className="meridian-commit-picker__scroller" ref={scrollbar} onKeyDown={jump}>
      <ul style={{ blockSize: virtualizer.getTotalSize() }}>
        {Array.from(pages, ([first, rows]) => (
          <CommitPage
            key={first}
            {...props}
            first={first}
            rows={rows}
            start={start}
            virtualizer={virtualizer}
          />
        ))}
      </ul>
    </div>
  );
}

function CommitPage({
  commits,
  selected,
  pick,
  retry,
  first,
  rows,
  start,
  virtualizer,
}: Choices & {
  readonly first: number;
  readonly rows: readonly VirtualItem[];
  readonly start: number;
  readonly virtualizer: RowWindow["virtualizer"];
}): React.JSX.Element | null {
  const clock = useBridgeClock();
  const { value } = useSubjectRead<
    readonly ReviewCommit[] | false,
    readonly ReviewCommit[] | false | undefined
  >(
    commits,
    String(first),
    (_key, signal) => commits.read(first, DIFF_FLOW_STEP_ROWS, signal).catch(() => false as const),
    { unsettled: () => undefined, settled: (result) => result },
  );
  if (!value) {
    const visible = virtualizer.range;
    const item = rows.find(
      (row) => visible && row.index >= visible.startIndex && row.index <= visible.endIndex,
    );
    return item ? (
      <li style={{ insetBlockStart: item.start }}>
        {value === false ? (
          <TryAgainButton onPress={retry} />
        ) : (
          <LoadingNotice clock={clock} title="Loading commits…" placement="inline" />
        )}
      </li>
    ) : null;
  }
  return (
    <>
      {rows.map((row) => {
        const index = start + row.index;
        const commit = value[index - first];
        return commit ? (
          <li
            key={commit.commitId}
            ref={virtualizer.measureElement}
            {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: row.index }}
            aria-posinset={index + 1}
            aria-setsize={commits.count}
            style={{ transform: `translateY(${String(row.start)}px)` }}
          >
            <CommitRow
              commit={commit}
              index={index}
              selected={selected}
              commits={commits}
              retry={retry}
              pick={pick}
            />
          </li>
        ) : null;
      })}
    </>
  );
}

function CommitRow({
  commit,
  index,
  selected,
  pick,
  commits,
  retry,
}: Choices & {
  readonly commit: ReviewCommit;
  readonly index: number;
}): React.JSX.Element {
  const copy = useClipboardCopy({ text: commit.commitId });
  const locale = useClockLocale();
  function choice(subject: React.ReactNode, scroll?: SubjectScroll): React.JSX.Element {
    return (
      <button
        type="button"
        className="meridian-clickable-word meridian-commit-picker__pick"
        aria-pressed={selected === commit.commitId}
        onClick={() => pick(commit)}
        {...scroll}
      >
        {subject} {formatDateTime(commit.landedAt, locale)} {commit.agent?.name}
      </button>
    );
  }
  return (
    <>
      <CopyButton clipboardCopy={copy} label={commit.shortId} />
      {commit.subjectBytes === undefined ? (
        choice(commit.subject)
      ) : (
        <LongSubject commit={commit} index={index} commits={commits} retry={retry}>
          {choice}
        </LongSubject>
      )}
    </>
  );
}

type SubjectScroll = Pick<React.ComponentProps<"button">, "ref" | "onScroll">;

type Piece = Awaited<ReturnType<ReviewCommits["subject"]>>;

interface Strip {
  readonly first: number;
  readonly pieces: readonly Piece[];
  readonly failed?: boolean;
}

// The subject, date and maker still form one button. Keep the adjacent text while
// crossing a piece boundary, compensating only for text added or removed on the left.
function LongSubject({
  commit,
  index,
  commits,
  retry,
  children,
}: Pick<List, "commits" | "retry"> & {
  readonly commit: ReviewCommit;
  readonly index: number;
  readonly children: (subject: React.ReactNode, scroll: SubjectScroll) => React.JSX.Element;
}): React.JSX.Element {
  const button = useRef<HTMLButtonElement>(null);
  const [requested, request] = useState<number>();
  const { value } = useSubjectRead<Piece | false, Strip>(
    commits,
    String(index),
    (_key, signal) =>
      requested === undefined
        ? undefined
        : commits.subject(index, requested, commit, signal).catch(() => false as const),
    {
      unsettled: () => ({ first: 0, pieces: [{ text: commit.subject, hasNext: true }] }),
      settled: (piece): Strip => {
        if (!piece || requested === undefined) return { ...value, failed: true };
        if (requested < value.first) {
          return { first: requested, pieces: [piece, ...value.pieces.slice(0, 2)] };
        }
        const pieces = [...value.pieces.slice(-2), piece];
        return { first: requested + 1 - pieces.length, pieces };
      },
    },
    requested ?? -1,
  );
  const { first, pieces } = value;
  const leading = useRef<{ index: number; width: number; offset: number }>(undefined);
  useLayoutEffect(() => {
    const box = button.current;
    if (!box) return;
    const width = box.firstElementChild?.getBoundingClientRect().width ?? 0;
    const previous = leading.current;
    if (previous && previous.index !== first) {
      const shift = previous.index < first ? -previous.width : width;
      // The final piece can be short. The browser may have clamped scrollLeft
      // already, so use the reading position saved before swapping the text.
      writeScrollOffset(box, "horizontal", previous.offset + shift, "measurement-compensation");
    }
    leading.current = { index: first, width, offset: box.scrollLeft };
    if (box.clientWidth && box.scrollWidth <= box.clientWidth) reveal(box);
  }, [first, pieces]);
  function reveal(box: HTMLButtonElement): void {
    const end = first + pieces.length;
    if (value.failed || (requested !== undefined && (requested < first || requested >= end)))
      return;
    if (pieces.at(-1)?.hasNext && box.scrollWidth - box.scrollLeft <= 2 * box.clientWidth)
      request(end);
    else if (first > 0 && box.scrollLeft < box.clientWidth && box.scrollWidth > box.clientWidth)
      request(first - 1);
  }
  return (
    <>
      {children(
        pieces.map((piece, offset) => <span key={first + offset}>{piece.text}</span>),
        {
          ref: button,
          onScroll: (event) => {
            const box = event.currentTarget;
            if (leading.current) leading.current.offset = box.scrollLeft;
            reveal(box);
          },
        },
      )}
      {value.failed && <TryAgainButton onPress={retry} />}
    </>
  );
}
