import { Activity, useState } from "react";

import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { CatalogHeader } from "#renderer/components/CatalogHeader/CatalogHeader.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useCatalogEditor } from "#renderer/registries/screens/hooks/useCatalogEditor.js";
import { skillListFeedFor } from "#renderer/services/daemon/skills.js";
import { useSkillListState } from "#renderer/store/skills/hooks/useSkillListState.js";
import { SkillEditor } from "./editor/SkillEditor.js";
import { SkillLibrary } from "./library/SkillLibrary.js";

import "./SkillsScreen.css";

/** Keep the search and live inventory while a folder replaces the list. */
export function Body({
  bridge,
  route,
  frameStore,
  hasServiceAnswered,
}: ScreenContext): React.JSX.Element {
  const [query, setQuery] = useState("");
  const reading = useSkillListState(skillListFeedFor(bridge), hasServiceAnswered);
  // The save reply and the stream may arrive in either order. A newer list always wins.
  const saved = useSubjectScopedState<SkillListEntry | undefined>(
    reading.state,
    undefined,
    () => undefined,
  );
  if (route.kind !== "skills") throw new Error("The Skills screen requires a skills address.");
  const subject = route.folder === "existing" ? `saved:${route.skillId}` : route.folder;
  const editorKey = useCatalogEditor(bridge, subject, hasServiceAnswered);
  return (
    <section className="meridian-skills" aria-label="Skills">
      {!hasServiceAnswered && editorKey === undefined ? (
        <CatalogHeader title="Skills" />
      ) : (
        <Activity mode={route.folder === undefined ? "visible" : "hidden"}>
          <SkillLibrary
            reading={reading}
            frameStore={frameStore}
            query={query}
            onSearch={setQuery}
          />
        </Activity>
      )}
      {editorKey !== undefined && route.folder !== undefined && (
        <SkillEditor
          hasServiceAnswered={hasServiceAnswered}
          route={route}
          saved={saved.value}
          onSaved={saved.publish}
          frameStore={frameStore}
          reading={reading}
          key={editorKey}
        />
      )}
    </section>
  );
}
