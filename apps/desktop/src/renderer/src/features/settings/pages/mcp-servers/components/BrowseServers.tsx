import { useId, useState, type ReactNode } from "react";

import {
  MCP_REGISTRY_MIN_QUERY_LENGTH,
  type McpRegistryServer,
} from "@ai-sidekicks/contracts/mcp/server";
import type { Clock } from "#renderer/lib/clock.js";
import { MCP_CONTROLS } from "../controls.js";
import { RegistryResults } from "./RegistryResults.js";
import { useTypingPause } from "../hooks/useTypingPause.js";
import type { SearchMcpRegistry } from "../mutation.js";

/**
 * How long typing must pause before the search is sent: one search per pause rather than one per
 * keystroke, each of which the service turns into a request to the public registry.
 */
const REGISTRY_SEARCH_PAUSE_MS = 300;

/** Each pause opens one search. Editing again immediately retires its results and pending page. */
export function BrowseServers(props: {
  readonly searchRegistry: SearchMcpRegistry;
  readonly clock: Clock;
  readonly onPick: (server: McpRegistryServer) => void;
  readonly onCancel: () => void;
}): ReactNode {
  const { searchRegistry, clock, onPick, onCancel } = props;
  const fieldId = useId();
  const lineId = useId();
  const [typed, setTyped] = useState("");
  const query = useTypingPause(clock, typed.trim(), REGISTRY_SEARCH_PAUSE_MS);
  return (
    <section className="meridian-mcp__browse" aria-label={MCP_CONTROLS.browse.label}>
      <h4 className="meridian-settings-page__section-head">{MCP_CONTROLS.browse.label}</h4>
      <label className="meridian-form__label" htmlFor={fieldId}>
        Search
      </label>
      <input
        id={fieldId}
        className="meridian-form__input"
        type="search"
        aria-describedby={lineId}
        autoComplete="off"
        spellCheck={false}
        value={typed}
        onChange={(event) => {
          setTyped(event.currentTarget.value);
        }}
      />
      <p id={lineId} className="meridian-settings-page__aside">
        {MCP_CONTROLS.browse.hint}
      </p>
      {query === typed.trim() && Array.from(query).length >= MCP_REGISTRY_MIN_QUERY_LENGTH && (
        <RegistryResults
          key={query}
          query={query}
          searchRegistry={searchRegistry}
          clock={clock}
          onPick={onPick}
        />
      )}
      <span className="meridian-mcp__add-actions">
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          onClick={onCancel}
        >
          Cancel
        </button>
      </span>
    </section>
  );
}
