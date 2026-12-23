import type { ReactNode } from "react";

import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatRelativeTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import { ServerStatusChip } from "./ServerStatusChip.js";
import {
  originName,
  placedOrigins,
  type ServerPolicy,
} from "#renderer/lib/mcp/override-origins.js";
import { placedPath } from "#renderer/lib/place.js";
import { isSwitchedOffIn } from "#renderer/lib/mcp/project-roots.js";
import { MCP_SCOPE_WORDS } from "#renderer/lib/mcp/scope-words.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

/** Keep the provider and project folder visible to distinguish servers with the same name. */
export function ServerListEntry(props: {
  readonly entry: McpServerInventoryEntry;
  readonly policy: ServerPolicy;
  readonly connectorPlaceName: string | undefined;
  readonly hasChecked: boolean;
  readonly isSelected: boolean;
  readonly onSelect: () => void;
  /** The projects attached to this computer, none until the project list is served. */
  readonly attachedProjects: readonly ProjectListEntry[];
  /** The instant the reading's age is counted to, in epoch milliseconds. */
  readonly nowMilliseconds: number;
}): ReactNode {
  const { entry, isSelected, onSelect, attachedProjects, nowMilliseconds } = props;
  // An origin no attached project holds draws nothing: no session of the app runs there.
  const switchedOffProjects = attachedProjects.filter((project) => isSwitchedOffIn(entry, project));
  const clockLocale = useClockLocale();
  const providerName = useProviderName(entry.provider);
  const displayName = entry.displayName ?? entry.serverName;
  return (
    <li>
      <button
        type="button"
        className="meridian-mcp__entry"
        aria-current={isSelected ? "true" : undefined}
        onClick={onSelect}
      >
        <span className="meridian-mcp__entry-identity">
          <WireFigure value={displayName} />
          <ServerStatusChip
            entry={entry}
            providerName={providerName}
            hasChecked={props.hasChecked}
          />
        </span>
        <span className="meridian-mcp__entry-place meridian-settings-page__aside">
          {providerName} ·{" "}
          {entry.scope === "plugin" ? (
            <>
              From plugin <WireFigure value={entry.scopeRef} />
            </>
          ) : entry.scope === "connector" ? (
            (props.connectorPlaceName ?? MCP_SCOPE_WORDS.connector)
          ) : (
            MCP_SCOPE_WORDS[entry.scope]
          )}
        </span>
        {(entry.scope === "local" || entry.scope === "project") && (
          <span className="meridian-settings-page__aside">
            <WireFigure value={placedPath(entry.scopeRef, entry.place)} />
          </span>
        )}
        {entry.observedAt && (
          <span className="meridian-mcp__updated">
            Updated{" "}
            <WireFigure
              value={formatRelativeTime(entry.observedAt, nowMilliseconds)}
              hoverLabel={formatZonedDateTime(entry.observedAt, clockLocale)}
            />
          </span>
        )}
        {switchedOffProjects.map((project) => (
          <span key={project.projectId} className="meridian-settings-page__aside">
            Off in {project.name}
          </span>
        ))}
        {props.policy.markers.map((marker) => (
          <span key={marker} className="meridian-settings-page__aside">
            {marker}
          </span>
        ))}
        {placedOrigins(entry.supersededIn).map((origin) => (
          <span
            key={originName(origin, [])}
            className="meridian-mcp__entry-note meridian-settings-page__aside"
          >
            Not used in <WireFigure value={originName(origin, attachedProjects)} /> · its own{" "}
            <WireFigure value={displayName} /> takes its place
          </span>
        ))}
        {!entry.supersededIn?.some((origin) => "managedLayer" in origin) ? null : (
          <span className="meridian-mcp__entry-note meridian-settings-page__aside">
            Not used · <WireFigure value={displayName} /> in Organization takes its place
          </span>
        )}
      </button>
    </li>
  );
}
