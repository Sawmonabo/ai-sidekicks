import { createContext, useLayoutEffect, useMemo, useState, type ReactNode } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { SessionDestinationsContext } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { sessionDestinationActs, type CloneDraft } from "./destination-acts.js";
import { SessionActionsContext, useWindowSessionActions } from "./hooks/useSessionActions.js";
import { OpenSessionListContext, useSessionNavigation } from "./hooks/useSessionNavigation.js";
import { useDraftStart } from "./hooks/useDraftStart.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import type { SessionStart } from "./start.js";

/** The list can reopen a clone even before the service knows its session. */
export const PendingClonesContext: React.Context<readonly CloneDraft[]> = createContext<
  readonly CloneDraft[]
>([]);

/** Submitted clones belong to the window, including through a leave guard or a change of route. */
export function SessionDestinationsProvider({
  context,
  children,
}: {
  readonly context: SessionStart["context"] & Pick<ScreenContext, "hasServiceAnswered">;
  readonly children: ReactNode;
}): React.JSX.Element {
  const { frameStore, draftStore } = context;
  const clock = useClock();
  const actions = useWindowSessionActions(context);
  const list = useSessionNavigation(context, actions.isDirectoryCurrent);
  const [pending, setPending] = useState<readonly CloneDraft[]>([]);
  const destinations = useMemo(
    () =>
      sessionDestinationActs({ frameStore, draftStore }, (draft) => {
        setPending((current) => [draft, ...current]);
      }),
    [frameStore, draftStore],
  );
  useLayoutEffect(() => {
    const release = pending.map(({ draftId, held }) => {
      function check(): void {
        if (draftStore.peekNewSession(draftId) !== held) {
          setPending((current) => current.filter((draft) => draft.draftId !== draftId));
        }
      }
      check();
      return draftStore.subscribe(draftId, check);
    });
    return () => {
      for (const unsubscribe of release) {
        unsubscribe();
      }
    };
  }, [draftStore, pending]);

  return (
    <SessionDestinationsContext value={destinations}>
      <PendingClonesContext value={pending}>
        {pending.map((draft) => (
          <ErrorBoundary key={draft.draftId} regionName="session start" clock={clock}>
            <CloneStart context={context} draft={draft} />
          </ErrorBoundary>
        ))}
        <OpenSessionListContext value={list}>
          <SessionActionsContext value={actions}>{children}</SessionActionsContext>
        </OpenSessionListContext>
      </PendingClonesContext>
    </SessionDestinationsContext>
  );
}

function CloneStart({
  context,
  draft,
}: {
  readonly context: SessionStart["context"];
  readonly draft: CloneDraft;
}): null {
  const { bridge, draftStore } = context;
  const { draftId, view } = draft;
  const clock = useClock();
  const { choice, start, flight } = useDraftStart(context, draft);
  const renderers = findComposerRenderers();
  if (renderers === undefined) {
    throw new Error("No composer is registered for new sessions.");
  }
  useLayoutEffect(() => {
    const retry =
      start === undefined
        ? undefined
        : () => {
            void start((store) => renderers.promote({ draftStore, draftId }, bridge, store, clock));
          };
    view.publish({
      chips: choice.chips,
      providerName: choice.lead?.providerName,
      notice: choice.notice,
      compaction: choice.compaction,
      isOutstanding: flight.isOutstanding,
      refusal: flight.refusal,
      retry,
    });
    if (!flight.hasStarted) {
      retry?.();
    }
  });
  return null;
}
