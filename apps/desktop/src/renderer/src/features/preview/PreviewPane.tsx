import { useCallback, useEffect, useRef, useState } from "react";
import {
  PREVIEW_ZOOM_FACTORS,
  type PreviewPageTarget,
  type PreviewNavigationTarget,
  type PreviewPageId,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { usePreview } from "#renderer/hooks/usePreview.js";
import {
  callDaemon,
  type DaemonReply,
  CALL_REJECTED_FALLBACK,
} from "#renderer/services/daemon/reply.js";

import { usePreviewPaneActs } from "./hooks/usePreviewPaneActs.js";
import { useNativePage } from "./hooks/useNativePage.js";
import { PreviewPaneContent, type PreviewChromeActs } from "./components/PreviewPaneContent.js";
import { activePageOf, type PageListReading } from "./page-list-reading.js";
import { AddressLineButton } from "./components/AddressLineButton.js";
import { usePageMarks } from "./hooks/usePageMarks.js";

/** The page list follows its session even when a new pane takes the same position. */
export function PreviewPane(context: PaneContextOf<"browser">): React.JSX.Element {
  const session = context.sessionStore;
  return session ? (
    <SessionPreview key={session.sessionId} context={context} session={session} />
  ) : (
    <PaneFrame kind="browser" sessionId={undefined}>
      Open a session to use Preview.
    </PaneFrame>
  );
}

function SessionPreview({
  context,
  session,
}: {
  context: PaneContextOf<"browser">;
  session: SessionStore;
}): React.JSX.Element {
  const { bridge, paneId } = context;
  const sessionId = session.sessionId as SessionId;
  const reading = usePreview(bridge, session);
  const pages: PageListReading =
    reading.pages === undefined
      ? { kind: "reading" }
      : reading.pages === null
        ? { kind: "ended" }
        : { kind: "served", frame: reading.pages };
  const page = activePageOf(pages);
  const pageId = page?.pageId;
  const failed = page?.loadState.kind === "failed";
  const visible = page && !page.released && !failed ? page : undefined;
  const paneActs = usePreviewPaneActs(bridge, paneId);
  const { run } = paneActs;
  const native = useNativePage(bridge, paneId, sessionId, visible, paneActs.refuseLocally);
  const marks = usePageMarks(bridge, session, visible, native, paneActs);
  const [movement, setMovement] = useState<
    { id: PreviewPageId; address: string; port: number } | undefined
  >();
  const report = useCallback(
    (operation: () => Promise<DaemonReply<unknown>>) => {
      run(async () => {
        const reply = await operation();
        if (reply.status === "served") return undefined;
        if (reply.refusal.code === "preview.addressRefused")
          return {
            ...reply.refusal,
            detail:
              reply.refusal.reason === "scheme"
                ? "Preview can only open web addresses."
                : "That’s not a web address.",
          };
        return reply.refusal;
      }, CALL_REJECTED_FALLBACK);
    },
    [run],
  );
  const open = useCallback(
    (target: PreviewPageTarget) => {
      report(async () => {
        const reply = await callDaemon(bridge, "preview.page.open", { sessionId, target });
        if (reply.status === "served") {
          const { pageId: id, address, movedFrom } = reply.value;
          setMovement(movedFrom === null ? undefined : { id, address, port: movedFrom });
        }
        return reply;
      });
    },
    [bridge, report, sessionId],
  );
  const automatic = useRef(false);
  useEffect(() => {
    if (reading.pages?.pages.length) automatic.current = true;
    if (automatic.current || !reading.pages || reading.servers?.length !== 1) return;
    const server = reading.servers[0];
    if (server) {
      automatic.current = true;
      open({ kind: "devServer", port: server.port });
    }
  }, [reading, open]);
  const navigate = (to: PreviewNavigationTarget): void => {
    if (pageId === undefined) {
      if (to.kind === "address") open(to);
      return;
    }
    report(async () => {
      const reply = await callDaemon(bridge, "preview.page.navigate", { sessionId, pageId, to });
      if (reply.status === "served") {
        const { address, movedFrom } = reply.value;
        setMovement(movedFrom === null ? undefined : { id: pageId, address, port: movedFrom });
      }
      return reply;
    });
  };
  const perform = (action: "stop" | "inspect" | "fill"): void => {
    run(async () => {
      await native.act(action);
      return undefined;
    }, CALL_REJECTED_FALLBACK);
  };
  const acts: PreviewChromeActs = {
    navigate: (address) => {
      navigate({ kind: "address", address });
    },
    goBack: () => {
      navigate({ kind: "back" });
    },
    goForward: () => {
      navigate({ kind: "forward" });
    },
    reload: () => {
      navigate({ kind: "reload" });
    },
    stopLoading: () => {
      perform("stop");
    },
    selectPage: (id) => {
      report(() => callDaemon(bridge, "preview.page.activate", { sessionId, pageId: id }));
    },
    closePage: (id) => {
      report(() => callDaemon(bridge, "preview.page.close", { sessionId, pageId: id }));
    },
    reorderPage: async (id, toIndex) => {
      const reply = await callDaemon(bridge, "preview.page.reorder", {
        sessionId,
        pageId: id,
        toIndex,
      });
      return reply.status === "refused" ? reply.refusal : undefined;
    },
  };
  const zoom = (change: -1 | 0 | 1): void => {
    if (!page) return;
    const zoomFactor =
      change === 0
        ? 1
        : PREVIEW_ZOOM_FACTORS[PREVIEW_ZOOM_FACTORS.indexOf(page.zoomFactor) + change];
    if (zoomFactor !== undefined && zoomFactor !== page.zoomFactor)
      report(() =>
        callDaemon(bridge, "preview.page.zoom.update", {
          sessionId,
          pageId: page.pageId,
          zoomFactor,
        }),
      );
  };
  return (
    <PreviewPaneContent
      {...context}
      pages={pages}
      navigation={
        page
          ? { kind: "served", state: page }
          : { kind: pages.kind === "ended" ? "ended" : "reading" }
      }
      acts={acts}
      pageHost={native.host}
      conditions={native.conditions}
      motion={native.picture}
      fill={() => perform("fill")}
      feedback={paneActs}
      root={native.root}
      inspect={() => {
        perform("inspect");
      }}
      zoom={zoom}
      movedFrom={
        movement && movement.id === pageId && movement.address === page?.address
          ? movement.port
          : undefined
      }
      marks={marks}
    >
      {page && failed ? (
        <div className="meridian-preview-pane__body">
          <span>{page.host} did not answer.</span>
          <AddressLineButton label="Try again" onActivate={acts.reload} />
        </div>
      ) : visible === undefined ? (
        <div className="meridian-preview-pane__body">
          {reading.servers === null || reading.pages === null
            ? "Preview couldn’t reconnect."
            : !reading.servers || !reading.pages
              ? "Looking for pages…"
              : reading.servers.length === 0
                ? "No dev server is running in this project."
                : reading.servers.map((server) => (
                    <button
                      type="button"
                      key={server.port}
                      className="meridian-preview-action"
                      onClick={() => {
                        open({ kind: "devServer", port: server.port });
                      }}
                    >
                      {server.name ?? server.framework ?? "localhost"}:{server.port}
                      {server.startedHere ? " · Started here" : ""}
                    </button>
                  ))}
        </div>
      ) : null}
    </PreviewPaneContent>
  );
}
