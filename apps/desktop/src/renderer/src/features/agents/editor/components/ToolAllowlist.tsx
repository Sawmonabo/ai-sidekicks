import { useState } from "react";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { savedToolLabel } from "#renderer/lib/tool-labels.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { inventoryCallsOver } from "#renderer/services/daemon/mcp/methods.js";
import {
  createMcpInventoryRead,
  missingSourceCount,
} from "#renderer/services/daemon/mcp/inventory.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useDraftProviderFailure,
  useProviderSections,
} from "#renderer/store/providers/hooks/useProviderSections.js";
import { CallbackTools } from "../../definitions/callback-tools/components/CallbackTools.js";

/** The provider's defaults and an explicit empty allowlist have different meanings at spawn. */
export function ToolAllowlist(props: {
  readonly hasServiceAnswered: boolean;
  readonly value: string[] | null;
  readonly onChange: ((names: string[] | null) => void) | undefined;
}): React.JSX.Element {
  const { value } = props;
  const onChange = useDraftProviderFailure() ? undefined : props.onChange;
  const [choosing, setChoosing] = useState(false);
  const exact = value !== null && (choosing || value.length > 0);
  const selected = value ?? [];
  function toggle(name: string): void {
    setChoosing(true);
    onChange?.(
      selected.includes(name) ? selected.filter((item) => item !== name) : [...selected, name],
    );
  }
  return (
    <section className="meridian-agent-stack">
      <h2>Tool allowlist</h2>
      {onChange === undefined ? (
        <span>{exact ? "Exactly these" : value === null ? "Provider defaults" : "No tools"}</span>
      ) : (
        <div className="meridian-agent-inline" role="group" aria-label="Tool allowlist">
          <button
            type="button"
            className="meridian-agent-choice"
            aria-pressed={!exact && value === null}
            onClick={() => {
              setChoosing(false);
              onChange(null);
            }}
          >
            Provider defaults
          </button>
          <button
            type="button"
            className="meridian-agent-choice"
            aria-pressed={!exact && value !== null}
            onClick={() => {
              setChoosing(false);
              onChange([]);
            }}
          >
            No tools
          </button>
          <button
            type="button"
            className="meridian-agent-choice"
            aria-pressed={exact}
            onClick={() => {
              setChoosing(true);
              // An empty selection must never give the agent the provider's default tools.
              if (value === null) onChange([]);
            }}
          >
            Exactly these
          </button>
        </div>
      )}
      {props.hasServiceAnswered && exact && (
        <ToolChoices selected={selected} onToggle={onChange === undefined ? undefined : toggle} />
      )}
      {exact && selected.length === 0 && (
        <span className="meridian-agent-note">No tools selected</span>
      )}
    </section>
  );
}

function ToolChoices(props: {
  readonly selected: readonly string[];
  readonly onToggle: ((name: string) => void) | undefined;
}): React.JSX.Element {
  const { selected, onToggle } = props;
  const bridge = usePlatformBridge();
  const clock = useClock();
  const providers = useProviderSections();
  const [callbacks, setCallbacks] = useState<readonly string[]>();
  const { state, read } = useWindowTriggeredRead(bridge.transportReconnect, bridge, undefined, () =>
    createMcpInventoryRead({ ...inventoryCallsOver(bridge), clock }),
  );
  const catalog = state.kind === "loaded" ? state.value : undefined;
  const missing = catalog === undefined ? 0 : missingSourceCount(catalog);
  const incomplete = catalog === undefined || missing > 0;
  const retry = () => read.refresh("user-request");
  const failed = state.kind !== "not-loaded" && state.retryStanding === "spent";
  const cause = catalog?.failedRoots.some((root) => root.cause === "noAccess")
    ? " · No access"
    : "";
  const servers = Array.from(new Set(catalog?.servers.map((entry) => entry.serverName)));
  const known = new Set([
    ...servers,
    ...(callbacks ?? []),
    ...providers.flatMap((provider) => provider.builtInTools.map((tool) => tool.name)),
  ]);
  const unlisted = selected.filter((name) => !known.has(name));
  function choice(name: string, label: string): React.ReactNode {
    if (onToggle === undefined)
      return selected.includes(name) ? <span key={name}>{label}</span> : null;
    return (
      <label className="meridian-agent-inline" key={name}>
        <input type="checkbox" checked={selected.includes(name)} onChange={() => onToggle(name)} />
        {label}
      </label>
    );
  }
  return (
    <div className="meridian-agent-stack">
      <strong>Tool servers and callback tools</strong>
      {incomplete && !failed && <LoadingNotice title="Loading…" clock={clock} />}
      <div className="meridian-agent-tool-options">{servers.map((name) => choice(name, name))}</div>
      {failed && (
        <CatalogFailure
          words={
            state.kind === "failed"
              ? refusedActWords("load tool servers", state.refusal)
              : `Couldn't load ${quantity(missing, "tool server source")}${cause}`
          }
          retry={retry}
        />
      )}
      <CallbackTools selected={selected} onToggle={onToggle} onListed={setCallbacks} />
      {providers.map((provider) => {
        const tools = provider.builtInTools.filter(
          (tool) => onToggle !== undefined || selected.includes(tool.name),
        );
        return tools.length === 0 ? null : (
          <div className="meridian-agent-stack" key={provider.provider}>
            <strong>{provider.name}</strong>
            <div className="meridian-agent-tool-options">
              {tools.map((tool) => choice(tool.name, tool.label))}
            </div>
          </div>
        );
      })}
      {unlisted.length > 0 && (
        <div className="meridian-agent-stack">
          <span className="meridian-agent-warning">
            {callbacks === undefined || incomplete
              ? "Saved tools not checked yet"
              : "No longer listed · still saved"}
          </span>
          <div className="meridian-agent-tool-options">
            {unlisted.map((name) => choice(name, savedToolLabel(name)))}
          </div>
        </div>
      )}
      <span className="meridian-agent-note">
        Excluding a tool removes its description in Claude Code · No token savings on Codex models
        that omit descriptions
      </span>
      <span className="meridian-agent-note">
        Codex helpers share the session’s tool servers · Access checked on each call
      </span>
    </div>
  );
}
