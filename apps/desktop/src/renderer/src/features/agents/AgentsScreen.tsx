import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { Activity, lazy, Suspense, useState } from "react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import { CatalogHeader } from "#renderer/components/CatalogHeader/CatalogHeader.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useCatalogEditor } from "#renderer/registries/screens/hooks/useCatalogEditor.js";
import { PendingScreenBody } from "#renderer/registries/screens/PendingScreenBody.js";
import { agentDefinitionFeedFor } from "#renderer/services/daemon/definitions.js";
import { useAgentDefinitions } from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { AgentLibrary } from "./library/AgentLibrary.js";
import "./AgentsScreen.css";

const Editor = lazy(async () => ({
  default: (await import("./editor/AgentEditor.js")).AgentEditor,
}));
const Plugins = lazy(async () => ({
  default: (await import("./plugins/PluginsScreen.js")).PluginsScreen,
}));

/** Keep the search and its live registry as a definition replaces the library. */
export function Body(context: ScreenContext): React.JSX.Element {
  const { route, frameStore, bridge, hasServiceAnswered } = context;
  const [query, setQuery] = useState("");
  const [copy, setCopy] = useState<AgentDefinitionListEntry>();
  const [returnTo, setReturnTo] = useState<string>();
  const reading = useAgentDefinitions(agentDefinitionFeedFor(bridge), hasServiceAnswered);
  // A save can be acknowledged before the list catches up. The next list wins.
  const committed = useSubjectScopedState<AgentDefinitionListEntry | undefined>(
    reading.state,
    undefined,
    () => undefined,
  );
  if (route.kind !== "sidekicks" && route.kind !== "sidekicks-plugins")
    throw new Error("The Sidekicks screen requires a Sidekicks address.");
  const subject =
    route.kind === "sidekicks"
      ? route.definition === "saved"
        ? `saved:${route.definitionId}`
        : route.definition
      : undefined;
  const editorKey = useCatalogEditor(bridge, subject, hasServiceAnswered);
  if (!hasServiceAnswered && editorKey === undefined)
    return (
      <section className="meridian-agents">
        <CatalogHeader title="Sidekicks" />
      </section>
    );
  const library = route.kind === "sidekicks" && route.definition === undefined;
  return (
    <section className="meridian-agents" aria-label="Sidekicks">
      <Activity mode={library ? "visible" : "hidden"}>
        <AgentLibrary
          frameStore={frameStore}
          query={query}
          onSearch={setQuery}
          reading={reading}
          returnTo={returnTo}
          onFocused={() => setReturnTo(undefined)}
          onNew={(source) => {
            setCopy(source);
            frameStore.navigate({ kind: "sidekicks", definition: "new" });
          }}
        />
      </Activity>
      {route.kind === "sidekicks-plugins" ? (
        <Suspense fallback={<PendingScreenBody />}>
          <Plugins navigation={frameStore} />
        </Suspense>
      ) : (
        route.definition !== undefined && (
          <Suspense fallback={<PendingScreenBody />}>
            <Editor
              context={context}
              key={editorKey}
              frameStore={frameStore}
              reading={reading}
              committed={committed.value}
              onSaved={committed.publish}
              definitionId={route.definition === "saved" ? route.definitionId : undefined}
              source={route.definition === "new" ? copy : undefined}
              onReturn={(id, saved) => {
                setCopy(undefined);
                setReturnTo(id);
                if (saved) setQuery("");
              }}
            />
          </Suspense>
        )
      )}
    </section>
  );
}
