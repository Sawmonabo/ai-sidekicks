import "./FileLines.css";

import { useMemo, useRef } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { HighlightedRange } from "#renderer/components/Markdown/highlight/HighlightedSource.js";
import { useCodeSpans } from "#renderer/components/Markdown/highlight/hooks/useCodeSpans.js";
import { useSyntaxSelection } from "#renderer/components/Markdown/highlight/hooks/useSyntaxSelection.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useFileWindow, type FileSource } from "../../hooks/useFileWindow.js";
import { diffGutterDigitCount } from "../../rows/gutter.js";
import { DIFF_LINE_KIND_LABELS, DIFF_NO_NEWLINE_AT_END_LABEL } from "../../rows/row-text.js";
import { fileLanguage, syntaxSource, syntaxWindowEnd, SYNTAX_WINDOW_LINES } from "../../syntax.js";
import type { ComparedRow } from "./version-reader.js";
import { FileWindowFailure } from "./FileWindowFailure.js";

/** A working file or one immutable version, optionally compared with its predecessor. */
export function FileLines(props: FileProps): React.JSX.Element {
  const scroller = useRef<HTMLDivElement>(null);
  const clock = useClock();
  const whenUnselected = useSyntaxSelection(scroller);
  const view = useFileWindow(props, scroller);
  const { items, start, virtualizer, held, jump, loading, widestNumber } = view;
  const failure = props.reloadFailure ?? view.failure;
  const retry = props.reloadFailure && props.reload ? props.reload : view.retry;
  const blocks = useMemo(() => (held ? splitForSyntax(held) : []), [held]);
  const first = start + (items[0]?.index ?? 0);
  const last = start + (items.at(-1)?.index ?? -1);
  const style = {
    "--meridian-diff-gutter-digits": String(diffGutterDigitCount(widestNumber)),
    blockSize: virtualizer.getTotalSize(),
    position: "relative",
  } as React.CSSProperties;
  return (
    <>
      {failure ? (
        <FileWindowFailure failure={failure} retry={retry} reload={props.reload} />
      ) : loading ? (
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      ) : null}
      <div
        ref={scroller}
        className="meridian-stored-file__body"
        tabIndex={0}
        role="group"
        aria-label="File contents"
        onCopy={copySelectedLines}
        onKeyDown={jump}
        onScroll={view.remember}
      >
        <div style={style}>
          {blocks.map((block) =>
            block.first > last || block.first + block.rows.length <= first ? null : (
              <SourceLines
                key={block.first}
                block={block}
                file={props}
                view={view}
                whenUnselected={whenUnselected}
              />
            ),
          )}
        </div>
      </div>
    </>
  );
}

type FileProps = FileSource & {
  readonly name?: string | undefined;
  readonly reloadFailure?: Refusal | undefined;
};
type View = ReturnType<typeof useFileWindow>;
type Block = NonNullable<View["held"]>;

// A block keeps its identity and syntax when a neighboring block enters or leaves the window.
// Its owner unmounts as soon as no drawn row needs those spans.
function SourceLines({
  block,
  file,
  view,
  whenUnselected,
}: {
  readonly block: Block;
  readonly file: FileProps;
  readonly view: View;
  readonly whenUnselected: ReturnType<typeof useSyntaxSelection>;
}): React.JSX.Element {
  const reader = useCodeSpanReader();
  const display = useMemo(
    () => linesToDraw(block.rows, file.comparison !== undefined),
    [block, file.comparison],
  );
  const currentSpans = useCodeSpans(
    display.current?.source,
    fileLanguage(file.name),
    reader,
    whenUnselected,
  );
  const previousSpans = useCodeSpans(
    display.previous?.source,
    fileLanguage(file.comparison?.previousName),
    reader,
    whenUnselected,
  );
  return (
    <>
      {view.items.map((row) => {
        const index = view.start + row.index - block.first;
        const line = display.lines[index];
        if (!line) return null;
        const removed = line.change === "removed";
        const change = removed ? -1 : line.change === "added" ? 1 : 0;
        const kind = removed ? "delete" : change > 0 ? "insert" : "context";
        const source = removed ? display.previous : display.current;
        const noTerminator = file.comparison && !line.continues && !line.ending;
        return (
          <div
            className="meridian-stored-file__line"
            key={row.key}
            ref={view.virtualizer.measureElement}
            data-index={row.index}
            data-change={change}
            aria-current={file.line === line.number && !removed}
            style={{
              transform: "translateY(" + String(row.start) + "px)",
              minBlockSize: view.height,
            }}
          >
            <span data-copy-excluded="">
              {file.comparison && (
                <span className="meridian-visually-hidden">{DIFF_LINE_KIND_LABELS[kind]}</span>
              )}
              <span aria-hidden="true">{line.continuation ? "" : String(line.number)}</span>
            </span>
            <code data-continuation={line.continuation || undefined} data-ending={line.ending}>
              <HighlightedRange
                text={line.text}
                spans={removed ? previousSpans : currentSpans}
                start={source?.starts[line.sourceIndex] ?? 0}
              />
            </code>
            {noTerminator && <em data-copy-excluded="">{DIFF_NO_NEWLINE_AT_END_LABEL}</em>}
          </div>
        );
      })}
    </>
  );
}

// Align to absolute line groups before applying the same byte limit as a diff hunk.
function splitForSyntax({ first, rows }: Block): Block[] {
  const blocks: Block[] = [];
  for (let start = 0; start < rows.length; ) {
    const limit = start + SYNTAX_WINDOW_LINES - ((first + start) % SYNTAX_WINDOW_LINES);
    const end = syntaxWindowEnd(start, Math.min(rows.length, limit), (i) => rows[i]?.raw.length);
    blocks.push({ first: first + start, rows: rows.slice(start, end) });
    start = end;
  }
  return blocks;
}

function linesToDraw(rows: readonly ComparedRow[], compare: boolean) {
  const current: string[] = [];
  const previous: string[] = [];
  const currentContinuations: boolean[] = [];
  const previousContinuations: boolean[] = [];
  const lines = rows.map((row) => {
    const ending = row.raw.endsWith("\r\n") ? "\r\n" : row.raw.endsWith("\n") ? "\n" : "";
    const text = row.raw.slice(0, row.raw.length - ending.length);
    const sourceIndex = row.change === "removed" ? previous.length : current.length;
    if (row.change !== "removed") {
      current.push(text);
      currentContinuations.push(row.continuation);
    }
    if (compare && row.change !== "added") {
      previous.push(text);
      previousContinuations.push(row.continuation);
    }
    return { ...row, text, ending, sourceIndex };
  });
  return {
    lines,
    current: syntaxSource(current, currentContinuations),
    previous: previous.length ? syntaxSource(previous, previousContinuations) : undefined,
  };
}

// A display continuation is not a line break. Preserve actual terminators where selected,
// including the final one. Only a change between two unterminated sides needs a separator.
function copySelectedLines(event: React.ClipboardEvent<HTMLDivElement>): void {
  const body = event.currentTarget;
  const selection = body.ownerDocument.getSelection();
  if (!selection?.rangeCount || selection.isCollapsed) return;
  const range = selection.getRangeAt(0);
  if (!body.contains(range.commonAncestorContainer)) return;
  const text: string[] = [];
  let ending: string | undefined;
  let throughEnd = false;
  for (const code of body.querySelectorAll("code")) {
    if (!range.intersectsNode(code)) continue;
    const part = range.cloneRange();
    if (!code.contains(part.startContainer)) part.setStart(code, 0);
    throughEnd = !code.contains(part.endContainer);
    if (throughEnd) part.setEnd(code, code.childNodes.length);
    if (ending !== undefined && !code.hasAttribute("data-continuation")) text.push(ending || "\n");
    text.push(part.toString());
    ending = code.dataset["ending"] ?? "";
  }
  if (text.length > 0) {
    if (throughEnd && ending) text.push(ending);
    event.clipboardData.setData("text/plain", text.join(""));
    event.preventDefault();
  }
}
