import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useWorkingChanges } from "#renderer/services/daemon/session/hooks/useWorkingChanges.js";
import type { InspectedCheckout } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** Show only counts and paths until the person asks Review for a patch. */
export function ChangesSection({
  session,
  checkout,
  frameStore,
}: {
  readonly session: SessionStore;
  readonly checkout: InspectedCheckout;
  readonly frameStore: WindowStore;
}): React.JSX.Element {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const { state, read } = useWorkingChanges(bridge, session, sessionId, true);
  const summary = state.kind === "loaded" ? state.value : undefined;
  function open(path?: string): void {
    session.composerRequests.review(path === undefined ? "changes" : { path });
    frameStore.paneOpenRequests.request({ sessionId, address: { kind: "diff", entity: checkout } });
  }
  return (
    <section aria-label="Changes">
      <header className="meridian-inspector__row">
        <h3>Changes</h3>
        {summary ? <Counts {...summary} /> : null}
      </header>
      {state.kind === "not-loaded" ? (
        <LoadingNotice clock={clock} placement="inline" title="Loading…" />
      ) : state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load changes", state.refusal)}
          onTryAgain={() => read?.refresh("user-request")}
        />
      ) : state.value.files === 0 ? (
        <span>Nothing changed here yet.</span>
      ) : (
        <>
          <ul className="meridian-inspector__list">
            {state.value.paths?.map((file) => (
              <li key={file.path}>
                <button
                  type="button"
                  className="meridian-inspector__row"
                  onClick={() => open(file.path)}
                >
                  <WireFigure value={file.path} hoverLabel={file.path} truncate />
                  <Counts {...file} />
                </button>
              </li>
            ))}
          </ul>
          <button type="button" className="meridian-clickable-word" onClick={() => open()}>
            Open in Review
          </button>
        </>
      )}
    </section>
  );
}

function Counts({
  additions,
  deletions,
}: {
  readonly additions: number;
  readonly deletions: number;
}): React.JSX.Element {
  return <WireFigure value={"+" + formatCount(additions) + " −" + formatCount(deletions)} />;
}
