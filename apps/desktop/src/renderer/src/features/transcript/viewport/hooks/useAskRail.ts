import { useCallback, useMemo, useState, useSyncExternalStore } from "react";
import { decodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import { TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import {
  readAskLabels,
  type SentMessage,
} from "#renderer/services/daemon/session/sent-messages.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { CONVERSATION_FLOOR_REM, SPACE_SCALE_REM, scaleStep } from "#renderer/styles/palette.js";
import { MOTION_DURATIONS_MS } from "#renderer/styles/motion.js";
import type { TranscriptViewportBinding } from "./useTranscriptViewport.js";

// Intentional dwell inside the edge, then enough time outside it to return to a nearby tick.
const ENTER_MS = 500;
const LEAVE_MS = 1000;

/** Only a pointer that asks for the rail pays for reading past the viewport's window. */
export function useAskRail(
  session: SessionStore,
  clock: Clock,
): {
  readonly host: React.RefCallback<HTMLDivElement>;
  readonly shown: boolean;
  readonly state: PushDrivenReadState<readonly SentMessage[]>;
} {
  const bridge = usePlatformBridge();
  const rem = useRootFontSizePx();
  const [phase, setPhase] = useState<"hidden" | "shown" | "fading">("hidden");
  const host = useCallback(
    (element: HTMLDivElement | null) => {
      if (!element?.parentElement) return;
      const surface = element.parentElement;
      const zone = scaleStep(SPACE_SCALE_REM, "space-5") * rem;
      // Measure the mark with its own CSS width, including changes of text size.
      const floor = CONVERSATION_FLOOR_REM * rem + zone + element.getBoundingClientRect().width;
      let timer: ScheduledHandle | undefined;
      let inside = false;
      let shown = false;
      function cancel(): void {
        if (timer !== undefined) clock.cancel(timer);
        timer = undefined;
      }
      function leave(): void {
        if (!inside) return;
        inside = false;
        cancel();
        if (!shown) return;
        timer = clock.scheduleTimeout(() => {
          shown = false;
          setPhase("fading");
          timer = clock.scheduleTimeout(
            () => setPhase("hidden"),
            MOTION_DURATIONS_MS["motion-quick"],
          );
        }, LEAVE_MS);
      }
      function move(event: PointerEvent): void {
        const rect = surface.getBoundingClientRect();
        if (
          event.pointerType === "touch" ||
          rect.width <= floor ||
          event.clientX < rect.right - zone ||
          event.clientX > rect.right ||
          event.clientY < rect.top ||
          event.clientY > rect.bottom
        ) {
          leave();
          return;
        }
        if (inside) return;
        inside = true;
        cancel();
        if (shown) return;
        setPhase("hidden");
        timer = clock.scheduleTimeout(() => {
          shown = true;
          setPhase("shown");
        }, ENTER_MS);
      }
      const release = observeElementResize(surface, () => {
        if (surface.getBoundingClientRect().width <= floor) {
          cancel();
          inside = false;
          shown = false;
          setPhase("hidden");
        }
      });
      surface.addEventListener("pointermove", move);
      surface.addEventListener("pointerleave", leave);
      surface.addEventListener("pointercancel", leave);
      return () => {
        cancel();
        release();
        surface.removeEventListener("pointermove", move);
        surface.removeEventListener("pointerleave", leave);
        surface.removeEventListener("pointercancel", leave);
        setPhase("hidden");
      };
    },
    [clock, rem],
  );
  const active = phase !== "hidden";
  const { state } = useWindowTriggeredRead<readonly SentMessage[]>(
    bridge.transportReconnect,
    session,
    active ? "asks" : undefined,
    () =>
      active
        ? new PushDrivenRead({
            origin: "ask-rail",
            clock,
            read: (signal) => readAskLabels(bridge, session, signal),
            subscribe: (refresh) =>
              subscribeToSessionEventKinds(
                session,
                [
                  USER_MESSAGE_EVENT_TYPE,
                  "user.message.moved",
                  TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE,
                  "session.restore.completed",
                ],
                refresh,
              ),
            shouldRetryFailedReads: true,
          })
        : undefined,
  );
  return { host, shown: phase === "shown", state };
}

/** Real offsets inside the measured window. Unloaded asks retain their order on either
 * side, with estimated space based on the measured window's average per ask. */
export function useAskPositions(
  binding: TranscriptViewportBinding,
  rows: readonly ProjectedTranscriptRow[],
  messages: readonly SentMessage[],
): { readonly positions: readonly number[]; readonly current: number } {
  const { scrollController, rowStartPx } = binding;
  const geometry = useSyncExternalStore(
    useCallback(
      (notify: () => void) => scrollController.subscribeToGeometry(notify),
      [scrollController],
    ),
    () => scrollController.geometry,
  );
  const height = Math.max(1, geometry?.contentHeight ?? 0);
  const middle = (geometry?.scrollTop ?? 0) + (geometry?.viewportHeight ?? 0) / 2;
  const layout = useMemo(() => {
    const topByCursor = new Map<string, number>();
    let first = Infinity;
    for (const row of rows) {
      if (!row.cursor) continue;
      first = Math.min(first, row.sequence);
      if (row.type === USER_MESSAGE_EVENT_TYPE) {
        const top = rowStartPx(row.id);
        if (top !== undefined) topByCursor.set(row.cursor, top);
      }
    }
    const measured = messages.map(({ cursor }) => topByCursor.get(cursor));
    const start = measured.findIndex((top) => top !== undefined);
    const end = measured.findLastIndex((top) => top !== undefined);
    const count = end - start + 1;
    const step = height / count;
    const before =
      start < 0 ? messages.filter(({ cursor }) => decodeEventCursor(cursor) < first).length : start;
    const offset = before * step;
    const total = height + (messages.length - (start < 0 ? 0 : count)) * step;
    // Preserve order across any released stretch inside the window as well. A stretch
    // takes the space between its two retained neighbours.
    const positions: number[] = [];
    let previous = -1;
    for (const [index, top] of measured.entries()) {
      if (index < before) positions.push(((index + 0.5) * step) / total);
      else if (index > end) positions.push(1 - ((messages.length - index - 0.5) * step) / total);
      else if (top !== undefined) {
        const position = (offset + top) / total;
        const left = positions[previous] ?? 0;
        for (let gap = positions.length; gap < index; gap += 1) {
          positions.push(left + ((position - left) * (gap - previous)) / (index - previous));
        }
        positions.push(position);
        previous = index;
      }
    }
    return { positions, total, offset };
  }, [rows, messages, rowStartPx, height]);
  const target = (layout.offset + middle) / layout.total;
  let current = 0;
  let best = Infinity;
  for (const [index, position] of layout.positions.entries()) {
    const gap = Math.abs(target - position);
    if (gap < best) {
      current = index;
      best = gap;
    }
  }
  return { positions: layout.positions, current };
}
