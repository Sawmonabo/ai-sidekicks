// The chrome: the rail, the sessions track, the banner stack, one region for the routed screen,
// and the box that measures the window's floor.
//
// The screen arrives as `children` so the frame depends on no feature. The background wrapper
// carries `inert` while a modal overlay is up: the dialog traps focus but leaves the rest of the
// app in the accessibility tree, and the wrapper is `display: contents` so the frame's grid still
// places the rail, the track and the column. `overlays` stays outside it, so the dialog remains
// reachable, and so do the toasts, drawn after the content so they paint over it.
//
// This is separate from `AppFrame.tsx` because the announcement hook below must run under the
// announcer provider that `AppFrame` mounts.

import { PaneEdgeDragContext } from "#renderer/components/PaneEdge/drag-context.js";
import { usePaneEdgeDrag } from "#renderer/components/PaneEdge/hooks/usePaneEdgeDrag.js";
import { PaneEdge } from "#renderer/components/PaneEdge/PaneEdge.js";
import type { SessionsTrackWidth } from "./hooks/useSessionsTrackWidth.js";
import { ScreenBack } from "#renderer/components/ScreenBack/ScreenBack.js";
import { RefusalBanner } from "#renderer/components/Refusal/RefusalBanner.js";
import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { type WindowBanner } from "#renderer/store/window/store.js";
import { useRefusalBannerAnnouncements } from "./hooks/useRefusalBannerAnnouncements.js";
import {
  NavigationRail,
  type NavigationRailProps,
  RAIL_ENTRY_TEMPLATES,
} from "../NavigationRail/NavigationRail.js";
import { railDestinationFor } from "#renderer/routing/readers.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import { formatRoute, type AppRoute } from "#renderer/routing/routes.js";
import type { WindowSize } from "#shared/window/size.js";
import { useReportWindowFloor } from "./hooks/useReportWindowFloor.js";
import { useAnimateSessionsTrack } from "./hooks/useAnimateSessionsTrack.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";

/** What a caller hands the frame chrome. */
export interface FrameChromeProps {
  readonly route: AppRoute;
  readonly rail: NavigationRailProps;
  readonly banners: readonly WindowBanner[];
  readonly onDismissBanner: (bannerId: string) => void;
  /** The screen the route resolves to. Mounted inside its own error boundary. */
  readonly children: React.ReactNode;
  /** Rendered above the screen: the palette, dialogs, anything window-scoped. */
  readonly overlays?: React.ReactNode;
  /** True while a modal overlay owns focus; the frame's background is `inert` meanwhile. */
  readonly modalOverlayOpen?: boolean;
  /** The window's toasts, over the content and under any dialog. */
  readonly toasts?: React.ReactNode;
  /** What the sessions track holds; with nothing, the track is closed and zero wide. */
  readonly sessionsTrack?: React.ReactNode;
  /** Both rail lists share a single device preference. */
  readonly sessionsTrackWidth?: SessionsTrackWidth;
  /** A single column showing a conversation keeps the sessions list mounted behind it. */
  readonly isSessionDetail?: boolean;
  readonly isFrameFolded?: boolean;
  readonly onFoldChange?: (isFolded: boolean) => void;
  /** The window's smallest size, in CSS px, reported on first layout and on every change. */
  readonly onWindowFloorChange: (floor: WindowSize) => void;
}

/** The same CSS floor measured before the first window and in each open frame. */
export function WindowFloor(props: {
  readonly ref: React.Ref<HTMLDivElement>;
  readonly children?: React.ReactNode;
}): React.JSX.Element {
  return (
    <div ref={props.ref} className="meridian-frame__window-floor" aria-hidden="true">
      {props.children}
    </div>
  );
}

/** The rail, banners and routed screen, with the background made inert under a modal overlay. */
export function FrameChrome(props: FrameChromeProps): React.JSX.Element {
  useRefusalBannerAnnouncements(props.banners);
  // The landing page and route errors are documents. Each workspace owns its scrolling panes.
  const scrollsAsPage = props.route.kind === "sessions" || props.route.kind === "not-found";
  const screenScrollbarRef = useDrawOverlayScrollbar<HTMLElement>(undefined, {
    isEnabled: scrollsAsPage,
  });
  const { floorRef, trackLimitsRef, trackLimits } = useReportWindowFloor(
    props.onWindowFloorChange,
    props.onFoldChange,
  );
  const edgeDrag = usePaneEdgeDrag(props.modalOverlayOpen);
  const trackWidth = props.sessionsTrackWidth;
  const notifications = props.rail.attention.isExpanded && !props.isSessionDetail;
  const listId = notifications
    ? props.rail.attention.controlsId
    : props.rail.sessionsList.controlsId;
  const style: FrameStyle =
    trackWidth?.widthPx === undefined
      ? {}
      : { "--meridian-track-preference": `${String(trackWidth.widthPx)}px` };
  const clock = useClock();
  const listName = notifications ? "Notifications" : "Sessions";
  // Keep the named target through a failed draw or retry, and retain the closing
  // list's own boundary until its track has finished moving.
  const sessionsTrack = useAnimateSessionsTrack(
    props.sessionsTrack === undefined ? undefined : (
      <ErrorBoundary
        subjectKey={listId}
        regionName={listName.toLowerCase()}
        clock={clock}
        frame={(line) => (
          <section id={listId} aria-label={listName}>
            {line}
          </section>
        )}
      >
        {props.sessionsTrack}
      </ErrorBoundary>
    ),
  );
  return (
    <div
      ref={sessionsTrack.frameRef}
      className="meridian-frame"
      style={style}
      data-resizing={edgeDrag.isResizing || undefined}
      data-sessions-track={sessionsTrack.state}
      data-session-detail={props.isSessionDetail || undefined}
      data-folded={props.isFrameFolded || undefined}
      onTransitionEnd={sessionsTrack.onTransitionEnd}
      onTransitionCancel={sessionsTrack.onTransitionEnd}
    >
      <div className="meridian-frame__background" inert={props.modalOverlayOpen === true}>
        <NavigationRail {...props.rail} />
        {sessionsTrack.content === undefined ? null : (
          // Inert while closing: content on its way out takes no focus and no press.
          <div
            className="meridian-frame__sessions-track"
            inert={sessionsTrack.state === "closing" || props.isSessionDetail === true}
          >
            {sessionsTrack.content}
          </div>
        )}
        <PaneEdgeDragContext value={edgeDrag}>
          {sessionsTrack.state === "open" && trackWidth && trackLimits && !props.isSessionDetail ? (
            <div className="meridian-frame__sessions-edge">
              <PaneEdge
                key={listId}
                controls={listId}
                labelledBy={listId}
                growKey="ArrowRight"
                place="start"
                measureLimits={() => trackLimits}
                onPreview={(widthPx) => {
                  const frame = sessionsTrack.frameRef.current;
                  if (widthPx === undefined) frame?.style.removeProperty(LIVE_WIDTH_PROPERTY);
                  else frame?.style.setProperty(LIVE_WIDTH_PROPERTY, `${String(widthPx)}px`);
                }}
                onSet={trackWidth.setWidth}
              />
            </div>
          ) : null}
          <div
            className="meridian-frame__column"
            inert={
              props.isFrameFolded &&
              !props.isSessionDetail &&
              (sessionsTrack.state === "opening" || sessionsTrack.state === "open")
            }
          >
            {props.isSessionDetail ? (
              <div className="meridian-frame__back">
                <ScreenBack
                  label="Sessions"
                  accessibleName="Back to sessions"
                  onBack={props.rail.sessionsList.onToggle}
                />
              </div>
            ) : null}
            {props.banners.length === 0 ? null : (
              <div className="meridian-frame__banners">
                {props.banners.map((banner) => (
                  <div key={banner.id} className="meridian-frame__banner">
                    {banner.dismissible ? (
                      <RefusalBanner
                        code={banner.code}
                        reason={banner.reason}
                        detail={banner.detail}
                        onDismiss={() => {
                          props.onDismissBanner(banner.id);
                        }}
                      />
                    ) : (
                      <RefusalBanner
                        code={banner.code}
                        reason={banner.reason}
                        detail={banner.detail}
                      />
                    )}
                  </div>
                ))}
              </div>
            )}
            <main
              className="meridian-frame__screen"
              ref={screenScrollbarRef}
              data-scrollable={scrollsAsPage || undefined}
            >
              {/* A focus move within the session row keeps every conversation mounted. */}
              <ErrorBoundary
                subjectKey={isViewRoute(props.route) ? "views" : formatRoute(props.route)}
                regionName={screenNameFor(props.route)}
                clock={clock}
              >
                {props.children}
              </ErrorBoundary>
            </main>
          </div>
        </PaneEdgeDragContext>
      </div>
      <WindowFloor ref={floorRef}>
        <div ref={trackLimitsRef} className="meridian-frame__track-limits" />
      </WindowFloor>
      {props.toasts}
      {props.overlays}
    </div>
  );
}

const LIVE_WIDTH_PROPERTY = "--meridian-track-preview";

interface FrameStyle extends React.CSSProperties {
  readonly "--meridian-track-preference"?: string;
}

/** A name a person would use, for the boundary's copy. Never a route id. */
function screenNameFor(route: AppRoute): string {
  if (route.kind === "session" || route.kind === "draft") {
    return "session";
  }
  if (route.kind === "pane-harness") {
    return "pane harness";
  }
  const destination = railDestinationFor(route);
  return destination === undefined
    ? "window"
    : RAIL_ENTRY_TEMPLATES[destination].label.toLowerCase();
}
