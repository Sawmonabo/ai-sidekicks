import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
import { useDaemonStartAction } from "#renderer/hooks/useDaemonStartAction.js";
import { useCallback, useEffect, useRef } from "react";
import {
  PREVIEW_ADDRESS_REFUSED_CODE,
  PREVIEW_ZOOM_FACTORS,
  type PreviewPageTarget,
  type PreviewNavigationTarget,
  type PreviewPageId,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePreview } from "#renderer/services/daemon/session/hooks/usePreview.js";
import {
  callDaemon,
  type DaemonReply,
  CALL_REJECTED_FALLBACK,
} from "#renderer/services/daemon/reply.js";

import { usePreviewPaneActs, type PreviewPaneActs } from "./hooks/usePreviewPaneActs.js";
import { useNativePage } from "./hooks/useNativePage.js";
import { PreviewPaneContent, type PreviewChromeActs } from "./components/PreviewPaneContent.js";
import { activePageOf, type PageListReading } from "./page-list-reading.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { usePageMarks } from "./hooks/usePageMarks.js";

/** The page list follows its session even when a new pane takes the same position. */
export function PreviewPane(context: PaneContextOf<"browser">): React.JSX.Element {
  const session = context.sessionStore;
  return session ? (
    <SessionPreview key={session.sessionId} context={context} session={session} />
  ) : (
    <PaneFrame kind="browser">Open a session to use Preview.</PaneFrame>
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
  const machine = useMachineName(bridge);
  const retry = useDaemonStartAction(bridge.daemon.requestStart);
  const reading = usePreview(bridge, session);
  const { project } = useSessionProject(
    sessionDirectoryFeedFor(bridge),
    projectListFeedFor(bridge),
    sessionId,
  );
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
  const report = useCallback(
    (operation: () => Promise<DaemonReply<unknown>>, control?: PreviewPaneActs["control"]) => {
      run(
        async () => {
          const reply = await operation();
          if (reply.status === "served") return undefined;
          if (reply.refusal.code === PREVIEW_ADDRESS_REFUSED_CODE)
            return {
              ...reply.refusal,
              detail:
                reply.refusal.reason === "scheme"
                  ? "Preview can only open web addresses."
                  : "Preview does not search. Type an address, not words.",
            };
          return reply.refusal;
        },
        CALL_REJECTED_FALLBACK,
        control,
      );
    },
    [run],
  );
  const open = useCallback(
    (target: PreviewPageTarget) => {
      report(() => callDaemon(bridge, "preview.page.open", { sessionId, target }));
    },
    [bridge, report, sessionId],
  );
  const selectPage = useCallback(
    (id: PreviewPageId) => {
      report(() => callDaemon(bridge, "preview.page.activate", { sessionId, pageId: id }), "tab");
    },
    [bridge, report, sessionId],
  );
  const restoring = useRef<PreviewPageId | undefined>(undefined);
  const releasedId = page?.released && !failed ? page.pageId : undefined;
  useEffect(() => {
    if (restoring.current === releasedId || (releasedId && !native.showing)) return;
    restoring.current = releasedId;
    if (releasedId) selectPage(releasedId);
  }, [releasedId, native.showing, selectPage]);
  const automatic = useRef(false);
  useEffect(() => {
    // A stopped server or an explicit close returns to the rows, even if only one is left.
    if (reading.pages?.pages.length || (reading.servers && reading.servers.length > 1))
      automatic.current = true;
    if (!native.showing || automatic.current || !reading.pages || reading.servers?.length !== 1)
      return;
    const server = reading.servers[0];
    if (server) {
      automatic.current = true;
      open({ kind: "devServer", port: server.port });
    }
  }, [reading, open, native.showing]);
  const navigate = (to: PreviewNavigationTarget): void => {
    if (pageId === undefined) {
      if (to.kind === "address") open(to);
      return;
    }
    report(() => callDaemon(bridge, "preview.page.navigate", { sessionId, pageId, to }));
  };
  const perform = (action: "inspect" | "fill"): void => {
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
    selectPage,
    closePage: (id) => {
      report(() => callDaemon(bridge, "preview.page.close", { sessionId, pageId: id }), "tab");
    },
    reorderPage: (id, toIndex) => {
      const result = callDaemon(bridge, "preview.page.reorder", {
        sessionId,
        pageId: id,
        toIndex,
      }).then((reply) => (reply.status === "refused" ? reply.refusal : undefined));
      run(() => result, CALL_REJECTED_FALLBACK, "move");
      return result;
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
  const location = page?.devServerPort === undefined ? undefined : URL.parse(page.address);
  const displayedPort = location?.port
    ? Number(location.port)
    : location?.protocol === "https:"
      ? 443
      : 80;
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
      remote={native.showing ? native.remote : undefined}
      machine={bridge.remote ? machine : undefined}
      claimed={native.claimed}
      {...(bridge.browser
        ? { fill: () => perform("fill"), inspect: () => perform("inspect") }
        : {})}
      feedback={paneActs}
      root={native.root}
      zoom={zoom}
      movedFrom={page?.devServerPort === displayedPort ? undefined : page?.devServerPort}
      marks={marks}
    >
      {bridge.remote && reading.pages === null ? (
        <div className="meridian-preview-pane__body meridian-preview-pane__body--failed">
          <InlineRefusal
            code="preview-unavailable"
            detail={`${machine} is not reachable.`}
            onTryAgain={() => {
              void retry().catch(() =>
                paneActs.refuseLocally("preview-unavailable", `${machine} is not reachable.`),
              );
            }}
          />
        </div>
      ) : page && failed ? (
        <div className="meridian-preview-pane__body meridian-preview-pane__body--failed">
          <InlineRefusal
            code="preview-unavailable"
            detail={`${page.host} did not answer.`}
            onTryAgain={acts.reload}
          />
        </div>
      ) : visible === undefined ? (
        <div className="meridian-preview-pane__body">
          {reading.servers === null || reading.pages === null
            ? "Preview couldn’t reconnect."
            : !reading.servers || !reading.pages || (releasedId && !paneActs.refusal)
              ? "Loading…"
              : reading.servers.length === 0
                ? `No dev server is running in ${project?.name ?? "this project"}`
                : reading.servers.map((server) => (
                    <button
                      type="button"
                      key={server.port}
                      className="meridian-preview-action"
                      onClick={() => {
                        open({ kind: "devServer", port: server.port });
                      }}
                    >
                      {server.name ? `${server.name} · ` : ""}
                      {server.framework ? `${server.framework} · ` : ""}
                      <code>localhost:{server.port}</code>
                      {server.startedHere ? (
                        <span className="meridian-preview-pane__origin"> · started here</span>
                      ) : null}
                    </button>
                  ))}
        </div>
      ) : null}
    </PreviewPaneContent>
  );
}
