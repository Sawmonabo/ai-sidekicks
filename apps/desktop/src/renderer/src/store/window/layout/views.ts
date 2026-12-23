import { type AppRoute } from "#renderer/routing/routes.js";

/** An open conversation or a draft still owned by this window. */
export type ViewRoute = Extract<AppRoute, { kind: "session" | "draft" }>;

/** A view keeps its identity when it moves and its width when it switches sessions. */
export interface SessionView {
  readonly id: string;
  readonly route: ViewRoute;
  readonly routeWriteCount?: number;
  readonly wasRestored?: boolean;
  readonly width: number;
}

/** The session views behind a window's selected destination, in reading order. */
export interface SessionViews {
  readonly views: readonly SessionView[];
  readonly focused: number;
}

/** Whether this address belongs in a session view. */
export function isViewRoute(route: AppRoute): route is ViewRoute {
  return route.kind === "draft" || route.kind === "session";
}

/** Select an existing view or switch only the focused view. */
export function showRoute(layout: SessionViews, route: AppRoute): SessionViews {
  if (!isViewRoute(route)) {
    return layout;
  }
  const views = [...layout.views];
  const existing = views.findIndex(({ route: shown }) =>
    route.kind === "session"
      ? shown.kind === "session" && shown.sessionId === route.sessionId
      : shown.kind === "draft" && shown.draftId === route.draftId,
  );
  const focused = existing < 0 ? layout.focused : existing;
  const previous = views[focused];
  views[focused] = {
    id: previous?.id ?? crypto.randomUUID(),
    route,
    routeWriteCount: (previous?.routeWriteCount ?? 0) + 1,
    width: previous?.width ?? 1,
  };
  return { views, focused };
}
