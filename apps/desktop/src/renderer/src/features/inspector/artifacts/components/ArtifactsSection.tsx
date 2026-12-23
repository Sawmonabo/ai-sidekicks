import { useContext, useMemo } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import {
  ChatArtifacts,
  useSessionArtifacts,
  type SessionArtifacts,
} from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ArtifactRow } from "./ArtifactRow.js";

/** A chat shares its live list with the conversation. A project only needs it while inspecting. */
export function ArtifactsSection(props: SectionProps): React.JSX.Element {
  const list = useContext(ChatArtifacts);
  return list?.session === props.session ? (
    <SectionContents list={list} isChat={props.isChat} />
  ) : (
    <InspectorArtifacts {...props} />
  );
}

interface SectionProps {
  readonly session: SessionStore;
  readonly isChat: boolean;
  readonly frameStore: WindowStore;
}

function InspectorArtifacts({ session, isChat, frameStore }: SectionProps): React.JSX.Element {
  const list = useSessionArtifacts(session, frameStore);
  return <SectionContents list={list} isChat={isChat} />;
}

function SectionContents({
  list,
  isChat,
}: {
  readonly list: SessionArtifacts;
  readonly isChat: boolean;
}): React.JSX.Element {
  const clock = useClock();
  const { open, refresh, state } = list;
  const rows = useMemo(
    () =>
      state.kind === "listed" ? state.rows.filter((row) => isChat || row.kind === "plan") : [],
    [state, isChat],
  );
  return (
    <section aria-label="Artifacts">
      <h3>Artifacts{rows.length ? " · " + formatCount(rows.length) : null}</h3>
      {state.kind === "loading" ? (
        <LoadingNotice clock={clock} title="Loading…" placement="inline" />
      ) : state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load artifacts", state.refusal)}
          onTryAgain={refresh}
        />
      ) : rows.length === 0 ? (
        <span>Nothing made here yet.</span>
      ) : (
        <ul className="meridian-inspector__list">
          {rows.map((row) => (
            <li key={row.manifest.id}>
              <ArtifactRow open={open} row={row} />
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
