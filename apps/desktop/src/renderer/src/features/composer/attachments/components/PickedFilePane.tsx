import { useCallback, useId, useLayoutEffect, useRef, useState } from "react";
import type { SessionAttachmentPreviewChunk } from "@ai-sidekicks/contracts/session/draft";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { PaneEdge } from "#renderer/components/PaneEdge/PaneEdge.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { PAGE_BYTES, readFileWindow } from "#renderer/services/artifacts/payload-read.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { CONVERSATION_FLOOR_REM, REVIEW_PANE_WIDTH_REM } from "#renderer/styles/palette.js";
import { readPick } from "../preview.js";
import type { PendingCopy } from "../staging.js";

/** Read a file beside the first message without creating a workspace or a session. */
export function PickedFilePane({
  bridge,
  file,
  close,
  restoreFocus,
  first,
}: {
  readonly bridge: PlatformBridge;
  readonly file: PendingCopy;
  readonly close: () => void;
  readonly restoreFocus: () => void;
  readonly first: SessionAttachmentPreviewChunk;
}): React.JSX.Element {
  const clock = useClock();
  const [page, setPage] = useState(0);
  const [width, setWidth] = useState<number>();
  const [preview, setPreview] = useState<number>();
  const [resizing, setResizing] = useState(false);
  const rem = useRootFontSizePx();
  const pane = useRef<HTMLElement>(null);
  const title = useId();
  const id = useId();
  const offset = page * PAGE_BYTES;
  const read = useCallback(
    (signal: AbortSignal) => readPick(bridge, file, signal, undefined, offset),
    [bridge, file, offset],
  );
  const { reply, retry } = useDaemonRead(page === 0 ? undefined : read);
  const current = page === 0 ? first : reply?.status === "served" ? reply.value : undefined;
  const content = current && readFileWindow(current.bytes, offset, current.sizeBytes);
  const measureLimits = useCallback(
    (element: HTMLElement) => {
      const floor = CONVERSATION_FLOOR_REM * rem;
      const available = element.parentElement?.getBoundingClientRect().width ?? 0;
      const maximumPx = Math.max(available / 2, available - floor);
      return { minimumPx: Math.min(floor, maximumPx), maximumPx };
    },
    [rem],
  );
  useLayoutEffect(() => {
    const element = pane.current;
    element?.focus({ preventScroll: true });
    return () => {
      if (element?.contains(element.ownerDocument.activeElement)) restoreFocus();
    };
  }, [restoreFocus]);
  return (
    <aside
      ref={pane}
      id={id}
      aria-labelledby={title}
      tabIndex={-1}
      className="meridian-composer-attachments__pane"
      data-resizing={resizing}
      style={{
        inlineSize: Math.max(
          CONVERSATION_FLOOR_REM * rem,
          preview ?? width ?? REVIEW_PANE_WIDTH_REM * rem,
        ),
        maxInlineSize: `max(50cqi, 100cqi - ${String(CONVERSATION_FLOOR_REM)}rem)`,
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.nativeEvent.isComposing) {
          event.preventDefault();
          event.stopPropagation();
          close();
        }
      }}
    >
      <PaneEdge
        measureLimits={measureLimits}
        labelledBy={title}
        controls={id}
        growKey="ArrowLeft"
        onPreview={setPreview}
        onSet={setWidth}
        onResizingChange={setResizing}
      />
      <header>
        <span id={title}>{file.name}</span>
        <button
          type="button"
          aria-label="Close"
          className="meridian-clickable-word"
          onClick={close}
        >
          <Glyph name="close" size={GLYPH_SIZE_CHROME} />
        </button>
      </header>
      {reply?.status === "refused" ? (
        <InlineRefusal {...reply.refusal} onTryAgain={retry} />
      ) : !current || !content ? (
        <LoadingNotice title="Loading…" placement="block" clock={clock} />
      ) : first.digest !== current.digest ? (
        <p>The file changed. Open it again.</p>
      ) : (
        <pre key={page} className="meridian-composer-attachments__text">
          {content.text}
        </pre>
      )}
      <footer>
        {page > 0 && (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => setPage(page - 1)}
          >
            Previous
          </button>
        )}
        {current?.digest === first.digest && content?.hasNext === true && (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => setPage(page + 1)}
          >
            Next
          </button>
        )}
      </footer>
    </aside>
  );
}
