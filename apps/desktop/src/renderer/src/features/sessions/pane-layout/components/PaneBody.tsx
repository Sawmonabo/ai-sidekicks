// The registered body a pane resolves to, the refusal that says why it has none, or the pane's
// frame alone while the session has not opened. Its own module so "address or refusal" is a named
// predicate instead of a condition inside `SessionPaneSlot`. The refusal wears the pane's own
// chrome, so it is dragged by its header like every pane and its words can be selected. A body
// that throws while drawing reads as one line with `Try again` under the pane header, so the
// pane can still be closed and every other region keeps drawing.

import { useCallback } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { LazyBodyFocusTransfer } from "#renderer/components/LazyBody/LazyBodyFocusTransfer.js";
import { PaneFrame, paneRegionName } from "#renderer/components/PaneFrame/PaneFrame.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { type PaneContext } from "#renderer/registries/panes/context.js";
import { type PaneDescriptor } from "#renderer/registries/panes/registry.js";
import { paneEntityKey } from "#renderer/routing/panes/entity-record.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";

/**
 * The registered body, the refusal that says why this pane has no address, or, before the session
 * opens, the frame alone.
 */
export function PaneBody(props: {
  readonly descriptor: PaneDescriptor;
  readonly context: PaneContext | Refusal;
  /** The frame can appear before the session store is ready for its body. */
  readonly isSessionOpen: boolean;
  /** A detached pane and the transcript have no neighboring pane to select. */
  readonly isFocused?: boolean;
}): React.ReactNode {
  const view = useSessionViews();
  const current = useLatestRef({ context: props.context, route: view.route });
  // Both detached and docked Inspectors can still be waiting for a heading or a limit.
  // A later choice inside this same pane doesn't change the layout's focused pane.
  const supersede = useCallback(() => {
    const { context, route } = current.current;
    if (!isPaneContext(context) || context.kind !== "inspector") return;
    // During restore the view (or the detached window) already has the session's address.
    const sessionId =
      context.sessionStore?.sessionId ??
      (route ? routeSessionId(route) : context.frameStore.activeSessionId);
    if (sessionId) context.frameStore.paneOpenRequests.retireInspector(sessionId);
  }, [current]);
  return (
    <LazyBodyFocusTransfer
      canRestoreFocus={view.isFocused && view.isCommandTarget && props.isFocused !== false}
      onControlFocus={props.descriptor.kind === "inspector" ? supersede : undefined}
    >
      <PaneContent {...props} />
    </LazyBodyFocusTransfer>
  );
}

function PaneContent(props: React.ComponentProps<typeof PaneBody>): React.ReactNode {
  const { context, descriptor } = props;
  const clock = useClock();
  if (!props.isSessionOpen) {
    return <PaneFrame kind={descriptor.kind} />;
  }
  if (!isPaneContext(context)) {
    return (
      <PaneFrame kind={descriptor.kind}>
        <InlineRefusal
          {...context}
          attempt={descriptor.kind === "inspector" ? context : undefined}
        />
      </PaneFrame>
    );
  }
  const entity = "entity" in context ? context.entity : undefined;
  return (
    <ErrorBoundary
      // A failure line leaves with the subject that threw; a re-pointed body drawing well stays.
      subjectKey={paneEntityKey(entity)}
      regionName={paneRegionName(descriptor.kind)}
      clock={clock}
      frame={(line) => <PaneFrame kind={descriptor.kind}>{line}</PaneFrame>}
    >
      <RegisteredBody descriptor={descriptor} context={context} />
    </ErrorBoundary>
  );
}

/** The registered body, drawn from its own render so a throw in `render` lands in the boundary. */
function RegisteredBody(props: {
  readonly descriptor: PaneDescriptor;
  readonly context: PaneContext;
}): React.ReactNode {
  return props.descriptor.render(props.context);
}

/** Whether what the pane layout resolved for a pane is an address or a refusal. */
function isPaneContext(resolved: PaneContext | Refusal): resolved is PaneContext {
  return !("code" in resolved);
}
