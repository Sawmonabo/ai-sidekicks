import { Fragment, type ReactNode } from "react";
import type { DaemonWorkInFlight } from "@ai-sidekicks/contracts/daemon/idle-restart";
import { RouteLink, type RouteNavigation } from "#renderer/components/RouteLink/RouteLink.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { navigationRoute } from "#renderer/routing/readers.js";

/** Name the work on the selected service. Idle terminal tabs need no action. */
export function WaitingWork({
  work,
  navigation,
  className,
}: {
  readonly work: DaemonWorkInFlight;
  readonly navigation?: RouteNavigation;
  readonly className: string;
}): React.JSX.Element {
  const parts: ReactNode[] = work.titles.map((title) => {
    if (!navigation) return title.title;
    const target =
      title.kind === "session"
        ? title
        : { kind: "workflowRun" as const, workflowRunId: title.workflowRunId };
    return (
      <RouteLink
        key={title.kind === "session" ? title.sessionId : title.workflowRunId}
        navigation={navigation}
        route={navigationRoute(target)}
        className="meridian-disclosure-trigger"
      >
        {title.title}
      </RouteLink>
    );
  });
  const { moreCount, terminalProviderSessionCount, terminalCount } = work;
  if (moreCount)
    parts.push(
      <Fragment key="more">
        and <WireFigure value={formatCount(moreCount)} /> more
      </Fragment>,
    );
  if (terminalProviderSessionCount)
    parts.push(
      <Fragment key="provider">
        <WireFigure value={formatCount(terminalProviderSessionCount)} />{" "}
        {terminalProviderSessionCount === 1 ? "Codex session" : "Codex sessions"} in a terminal
      </Fragment>,
    );
  if (terminalCount)
    parts.push(
      <Fragment key="shell">
        <WireFigure value={formatCount(terminalCount)} />{" "}
        {terminalCount === 1 ? "command" : "commands"} in a terminal
      </Fragment>,
    );
  return (
    <p className={className}>
      {parts.flatMap((part, index) => (index === 0 ? [part] : [" · ", part]))}
    </p>
  );
}
