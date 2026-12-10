import type { ReactNode } from "react";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatRelativeTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import { MCP_SERVER_STATUS_WORDS } from "#renderer/lib/mcp-server-status-words.js";
import { managedLayersOf, placedOrigins, type McpPlacedOrigin } from "../override-origins.js";
import { isProjectRoot } from "../project-roots.js";
import { MCP_SCOPE_WORDS } from "../scope-words.js";
import { toneForServerStatus } from "../status-tone.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

/**
 * One server in the list, pressed to select it: its name, provider, where it applies and its
 * state word, with `Off in` each attached project it is switched off in, by the project's name and
 * once each, `Off by policy` where a managed layer keeps
 * it out, and the reading's age, and, for a copy not used in a project or set aside by the
 * organization's own copy, which one takes its place, as the daemon served it.
 *
 * Two same-named servers in two places are two entries, told apart by their place words.
 */
export function ServerListEntry(props: {
  readonly entry: McpServerInventoryEntry;
  readonly isSelected: boolean;
  readonly onSelect: () => void;
  /** The projects attached to this computer, none until the project list is served. */
  readonly attachedProjects: readonly ProjectListEntry[];
  /** The instant the reading's age is counted to, in epoch milliseconds. */
  readonly nowMilliseconds: number;
}): ReactNode {
  const { entry, isSelected, onSelect, attachedProjects, nowMilliseconds } = props;
  // An origin no attached project holds draws nothing: no session of the app runs there.
  const switchedOffProjects = attachedProjects.filter((project) =>
    placedOrigins(entry.disabledIn).some((origin) => isProjectRoot(project, origin)),
  );
  const clockLocale = useClockLocale();
  const providerName = useProviderName(entry.provider);
  return (
    <li>
      <button
        type="button"
        className="meridian-mcp__entry"
        aria-current={isSelected ? "true" : undefined}
        onClick={onSelect}
      >
        <span className="meridian-mcp__entry-identity">
          <WireFigure value={entry.serverName} />
          <Chip label={providerName} />
          <Chip
            label={MCP_SERVER_STATUS_WORDS[entry.status]}
            tone={toneForServerStatus(entry.status)}
          />
          {switchedOffProjects.map((project) => (
            <span key={project.projectId} className="meridian-settings-page__aside">
              · Off in {project.name}
            </span>
          ))}
          {managedLayersOf(entry.disabledIn).length === 0 ? null : (
            <span className="meridian-settings-page__aside">· Off by policy</span>
          )}
          {entry.observedAt === undefined ? null : (
            <>
              <span className="meridian-settings-page__aside">· updated</span>
              <WireFigure
                value={formatRelativeTime(entry.observedAt, nowMilliseconds)}
                hoverLabel={formatZonedDateTime(entry.observedAt, clockLocale)}
              />
            </>
          )}
        </span>
        <span className="meridian-mcp__entry-place meridian-settings-page__aside">
          {entry.scope === "plugin" ? (
            <>
              From plugin <WireFigure value={entry.scopeRef} />
            </>
          ) : (
            MCP_SCOPE_WORDS[entry.scope]
          )}
        </span>
        {placedOrigins(entry.supersededIn).map((origin) => (
          <span
            key={placedPathWords(origin)}
            className="meridian-mcp__entry-note meridian-settings-page__aside"
          >
            Not used in <WireFigure value={placedPathWords(origin)} /> · its own{" "}
            <WireFigure value={entry.serverName} /> takes its place
          </span>
        ))}
        {managedLayersOf(entry.supersededIn).length === 0 ? null : (
          <span className="meridian-mcp__entry-note meridian-settings-page__aside">
            Not used · <WireFigure value={entry.serverName} /> in Organization takes its place
          </span>
        )}
      </button>
    </li>
  );
}

// A project's or a settings file's path, with the distribution it is in where it is in one.
function placedPathWords(origin: McpPlacedOrigin): string {
  return origin.place === undefined ? origin.path : `${origin.path} · ${origin.place.distro}`;
}
