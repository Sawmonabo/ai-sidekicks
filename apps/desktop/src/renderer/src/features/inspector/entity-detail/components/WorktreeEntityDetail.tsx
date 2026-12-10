// A worktree's record: one checkout, bound as an execution root.

import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

import { EntityRecord } from "./EntityRecord.js";
import { instantFacet, readBodyMember, wireFacet, type EntityDetailProps } from "../facets.js";

/** The worktree record body: worktree, workspace, actor and last touch. */
export function WorktreeEntityDetail(props: EntityDetailProps): React.JSX.Element {
  const clockLocale = useClockLocale();
  return (
    <EntityRecord
      glyph="worktree"
      heading="Worktree"
      entityId={props.entityId}
      state={props.entity?.state}
      isInitialized={props.isInitialized}
      hasRecord={props.entity !== undefined}
      degradedCause={props.degradedCause}
      degradedConsequence={
        "a worktree that has since been merged or retired could still read as ready."
      }
      absentTitle="No worktree with this identifier is in the session"
      facets={[
        wireFacet("Worktree", readBodyMember(props.entity, "worktreeId")),
        wireFacet("Workspace", readBodyMember(props.entity, "workspaceId")),
        wireFacet("Actor", readBodyMember(props.entity, "actor")),
        instantFacet("Last touched", props.entity?.touchedAt, clockLocale),
      ]}
    />
  );
}
