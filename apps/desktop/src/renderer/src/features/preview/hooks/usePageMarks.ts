import { useCallback, useEffect, useRef, useState } from "react";
import {
  PREVIEW_MARK_SNAPSHOT_NOT_HELD_CODE,
  type PreviewPage,
  type PreviewMark,
  type PreviewPageId,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionAttachmentSummary } from "@ai-sidekicks/contracts/session/draft";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { PreviewPicture } from "#shared/preview.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import { useDraftSaveLine } from "#renderer/store/session/hooks/useDraftSaveLine.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon, CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { markedPicture } from "../marks.js";
import type { NativePage } from "./useNativePage.js";
import type { PreviewPaneActs } from "./usePreviewPaneActs.js";

/** The page, its snapshot generation and its picture stay together until the marks are cleared. */
export interface PageMarks {
  readonly available: boolean;
  readonly busy: boolean;
  readonly saveRefusal: ExtendedRefusal | undefined;
  readonly sheet: Sheet | undefined;
  readonly tool: Tool | undefined;
  readonly color: string | undefined;
  choose(tool: Tool): void;
  recolor(color: string): void;
  replace(marks: readonly PreviewMark[]): void;
  editNote(index: number, text: string): void;
  saveNote(): void;
  send(): void;
  resume(): void;
}

/** Keep the frozen picture on Escape. Subsequent changes replace the same draft attachment. */
export function usePageMarks(
  bridge: PlatformBridge,
  session: SessionStore,
  page: PreviewPage | undefined,
  native: NativePage,
  acts: PreviewPaneActs,
): PageMarks {
  const sessionId = session.sessionId as SessionId;
  const [tool, setTool] = useState<Tool | undefined>();
  const [color, recolor] = useState<string | undefined>();
  const [busy, setBusy] = useState(false);
  const ticket = useRef(0);
  const staging = useRef<number | undefined>(undefined);
  const editing = useRef<{ sheet: Sheet; index: number; text: string } | undefined>(undefined);
  const pageId = page?.pageId;
  const { owner, refusal: saveRefusal } = useDraftSaveLine(session, pageId);
  const { value: sheet, publish: setSheet } = useSubjectScopedState<Sheet | undefined>(
    session,
    pageId,
    () => undefined,
  );
  useEffect(() => {
    setTool(undefined);
    setBusy(false);
    return () => {
      ticket.current++;
      editing.current = undefined;
      staging.current = undefined;
    };
  }, [session, pageId]);
  const { act } = native;
  const { refuseLocally } = acts;
  const finish = useCallback(() => {
    setTool(undefined);
    void act("resume").catch(() => {
      refuseLocally("preview-unavailable", "Couldn’t resume this page.");
    });
  }, [act, refuseLocally]);
  const stagedId = sheet?.staged?.artifactId;
  useEffect(() => {
    if (!stagedId || busy) return;
    const expected = ticket.current;
    return session.composerRequests.onAttachmentRemoved(stagedId, () => {
      // A revision drops its predecessor while this pane already owns a newer send.
      if (ticket.current !== expected) return;
      editing.current = undefined;
      setSheet(undefined);
      if (tool) finish();
    });
  }, [session, stagedId, busy, tool, finish, setSheet]);
  const resume = (): void => {
    // Escape is claimed while a send is pending. Keep its ticket so the next edit replaces
    // the attachment that send creates. A focused note may disappear without a blur.
    if (busy || staging.current !== undefined) return;
    saveNote();
    finish();
  };
  const choose = (choice: Tool): void => {
    if (!page || busy || staging.current !== undefined) return;
    if (tool === choice) {
      resume();
      return;
    }
    if (tool && sheet) {
      setTool(choice);
      return;
    }
    const expected = ++ticket.current;
    setBusy(true);
    acts.run(async () => {
      let frozen = false;
      try {
        if (sheet?.marks.length) {
          await native.act("hold");
        } else {
          const capture = await native.act("freeze");
          if (!capture) throw new Error("The view is unavailable.");
          const response = await callDaemon(bridge, "preview.mark.snapshot", {
            sessionId,
            pageId: page.pageId,
          });
          if (response.status === "refused") return response.refusal;
          if (expected !== ticket.current) return undefined;
          setSheet({
            picture: capture,
            pageId: page.pageId,
            generation: response.value.snapshotGeneration,
            address: page.address,
            marks: [],
          });
        }
        if (expected === ticket.current) {
          frozen = true;
          setTool(choice);
        }
        return undefined;
      } finally {
        if (expected === ticket.current) {
          setBusy(false);
          if (!frozen) await native.act("resume");
        }
      }
    }, CALL_REJECTED_FALLBACK);
  };
  const stage = (current: Sheet, focus: boolean): void => {
    if (staging.current !== undefined) return;
    const { marks, pageId: source, address, picture, generation, staged } = current;
    const artifactId = staged?.artifactId;
    const [first, ...others] = marks;
    const expected = ++ticket.current;
    staging.current = expected;
    const save = (
      attachmentEdit: NonNullable<DraftHandBack["attachmentEdit"]>,
    ): Promise<ExtendedRefusal | undefined> =>
      session.composerRequests.returnToDraft({
        words: "",
        attachmentEdit,
        saveFailureOwner: owner,
      });
    setBusy(true);
    acts.run(async () => {
      try {
        if (!first) {
          if (!artifactId) return undefined;
          const removed = await callDaemon(bridge, "session.attachment.remove", {
            kind: "staged",
            sessionId,
            artifactId,
          });
          if (removed.status === "refused") return removed.refusal;
          if (expected === ticket.current) {
            // Removing the chip releases the daemon's frozen snapshot too.
            setSheet(undefined);
            finish();
          }
          await save({ previous: artifactId, next: undefined, focus: false });
          return undefined;
        }
        if (staged?.retry === marks) {
          const retry = session.composerRequests.retryAttachmentSave(
            staged.artifactId,
            owner,
            focus,
          );
          if (retry) {
            const failure = await retry;
            if (!failure && expected === ticket.current) {
              setSheet({ ...current, staged: { artifactId: staged.artifactId } });
              if (focus) finish();
            }
            return undefined;
          }
        }
        const element = native.root.current;
        if (!element) throw new Error("The page is unavailable.");
        const image = await markedPicture(element, picture, marks);
        const reply = await callDaemon(bridge, "preview.mark.send", {
          sessionId,
          pageId: source,
          image,
          address,
          width: Math.round(picture.width),
          snapshotGeneration: generation,
          marks: [first, ...others],
        });
        if (reply.status === "refused") {
          if (
            reply.refusal.code === PREVIEW_MARK_SNAPSHOT_NOT_HELD_CODE &&
            expected === ticket.current
          ) {
            setSheet(undefined);
            finish();
          }
          return reply.refusal;
        }
        const attachment = reply.value.staged;
        const failure = await save({ previous: artifactId, next: attachment, focus });
        if (expected === ticket.current) {
          setSheet({
            ...current,
            staged: { artifactId: attachment.artifactId, ...(failure ? { retry: marks } : {}) },
          });
          if (!failure && focus) finish();
        }
        return undefined;
      } finally {
        if (staging.current === expected) staging.current = undefined;
        if (expected === ticket.current) setBusy(false);
      }
    }, CALL_REJECTED_FALLBACK);
  };
  const saveNote = (): void => {
    const draft = editing.current;
    if (!draft || busy || sheet !== draft.sheet) return;
    editing.current = undefined;
    const mark = sheet.marks[draft.index];
    const note = draft.text.trim() || null;
    if (!mark || mark.kind === "stroke" || note === mark.note) return;
    const marks = sheet.marks.map((entry, i) => (i === draft.index ? { ...mark, note } : entry));
    const next = { ...sheet, marks };
    setSheet(next);
    if (sheet.staged) stage(next, false);
  };
  return {
    available: page !== undefined,
    busy,
    saveRefusal,
    sheet,
    tool,
    color,
    recolor,
    choose,
    resume,
    editNote: (index, text) => {
      if (sheet && !busy) editing.current = { sheet, index, text };
    },
    saveNote,
    replace: (marks) => {
      if (!sheet || busy) return;
      let count = 0;
      const renumbered = marks.map((mark) =>
        mark.kind === "stroke" ? mark : { ...mark, number: ++count },
      );
      const next = { ...sheet, marks: renumbered };
      if (!sheet.staged || marks.length) setSheet(next);
      if (sheet.staged) stage(next, false);
    },
    send: () => {
      if (sheet && !busy) stage(sheet, true);
    },
  };
}

type Tool = PreviewMark["kind"];

interface Sheet {
  readonly pageId: PreviewPageId;
  readonly picture: PreviewPicture;
  readonly generation: number;
  readonly address: string;
  readonly marks: readonly PreviewMark[];
  readonly staged?: {
    readonly artifactId: SessionAttachmentSummary["artifactId"];
    readonly retry?: readonly PreviewMark[];
  };
}
