import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import { paneBodyForKind } from "#renderer/registries/panes/body-for-kind.js";
import type { PaneContext } from "#renderer/registries/panes/context.js";
import { StoredFile } from "../diff/components/StoredFile/StoredFile.js";

/** A chat reads a saved path without any checkout controls. */
export const Body: (context: PaneContext) => React.ReactNode = paneBodyForKind(
  "file",
  ({ entity, sessionStore, bridge }) => (
    <PaneFrame kind="file" sessionId={sessionStore?.sessionId} entity={entity}>
      <StoredFile
        key={JSON.stringify([entity.id, entity.line])}
        sessionId={sessionStore?.sessionId}
        line={entity.line}
        artifactId={entity.id as ArtifactId}
        name={entity.name}
        bridge={bridge}
      />
    </PaneFrame>
  ),
);
