import { useEffect, useRef, useState } from "react";
import type {
  PreviewPage,
  PreviewMark,
  PreviewPageId,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { PreviewPicture } from "#shared/preview.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon, CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import type { NativePage } from "./useNativePage.js";
import type { PreviewPaneActs } from "./usePreviewPaneActs.js";

/** The page, its snapshot generation and its picture stay together until the marks are cleared. */
export interface PageMarks {
  readonly available: boolean;
  readonly busy: boolean;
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
  const [saved, setSheet] = useState<Sheet | undefined>();
  const [busy, setBusy] = useState(false);
  const ticket = useRef(0);
  const editing = useRef<{ sheet: Sheet; index: number; text: string } | undefined>(undefined);
  const pageId = page?.pageId;
  const sheet = saved?.pageId === pageId ? saved : undefined;
  useEffect(() => {
    setTool(undefined);
    setBusy(false);
    return () => {
      ticket.current++;
      editing.current = undefined;
    };
  }, [pageId]);
  const resume = (): void => {
    // Escape is claimed while a send is pending. Keep its ticket so the next edit replaces
    // the attachment that send creates. A focused note may disappear without a blur.
    if (busy) return;
    saveNote();
    setTool(undefined);
    void native.act("resume").catch(() => {
      acts.refuseLocally("preview-unavailable", "Couldn’t resume this page.");
    });
  };
  const choose = (choice: Tool): void => {
    if (!page || busy) return;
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
    const { marks, pageId: source, address, picture, generation, artifactId } = current;
    const [first, ...others] = marks;
    const expected = ++ticket.current;
    setBusy(true);
    acts.run(async () => {
      try {
        if (!first) {
          if (!artifactId) return undefined;
          const removed = await callDaemon(bridge, "session.attachment.remove", {
            sessionId,
            artifactId,
          });
          if (removed.status === "refused") return removed.refusal;
          if (expected === ticket.current)
            setSheet({ pageId: source, address, picture, generation, marks: [] });
          return await session.composerRequests.returnToDraft({
            words: "",
            attachmentEdit: { previous: artifactId, next: undefined, focus: false },
          });
        }
        const reply = await callDaemon(bridge, "preview.mark.send", {
          sessionId,
          pageId: source,
          image: picture.image,
          address,
          width: Math.round(picture.width),
          snapshotGeneration: generation,
          marks: [first, ...others],
        });
        if (reply.status === "refused") return reply.refusal;
        const { staged } = reply.value;
        if (expected === ticket.current) setSheet({ ...current, artifactId: staged.artifactId });
        const refusal = await session.composerRequests.returnToDraft({
          words: "",
          attachmentEdit: { previous: artifactId, next: staged, focus },
        });
        if (focus && !refusal && expected === ticket.current) resume();
        return refusal;
      } finally {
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
    if (sheet.artifactId) stage(next, false);
  };
  return {
    available: page !== undefined,
    busy,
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
      if (!sheet.artifactId || marks.length) setSheet(next);
      if (sheet.artifactId) stage(next, false);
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
  readonly artifactId?: ArtifactId;
}
