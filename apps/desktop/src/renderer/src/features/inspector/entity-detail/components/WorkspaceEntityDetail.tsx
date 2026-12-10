// A workspace's record: the durable side of a repo mount.

import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

import { EntityRecord } from "./EntityRecord.js";
import { instantFacet, readBodyMember, wireFacet, type EntityDetailProps } from "../facets.js";

/** The workspace record body: repo mount, workspace, actor and last touch. */
export function WorkspaceEntityDetail(props: EntityDetailProps): React.JSX.Element {
  const clockLocale = useClockLocale();
  return (
    <EntityRecord
      glyph="workspace"
      heading="Workspace"
      entityId={props.entityId}
      state={props.entity?.state}
      isInitialized={props.isInitialized}
      hasRecord={props.entity !== undefined}
      degradedCause={props.degradedCause}
      degradedConsequence="the state below may predate the preparation that finished it."
      absentTitle="No workspace with this identifier is in the session"
      facets={[
        wireFacet("Repo mount", readBodyMember(props.entity, "repoMountId")),
        wireFacet("Workspace", readBodyMember(props.entity, "workspaceId")),
        wireFacet("Actor", readBodyMember(props.entity, "actor")),
        instantFacet("Last touched", props.entity?.touchedAt, clockLocale),
      ]}
    />
  );
}
