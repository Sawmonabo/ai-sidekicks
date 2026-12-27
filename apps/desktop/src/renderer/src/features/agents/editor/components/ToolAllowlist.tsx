import { useMemo, useState } from "react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type { AgentToolChoice, AgentToolContext } from "@ai-sidekicks/contracts/callback-tool";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { bindingOf } from "#renderer/lib/mcp/binding.js";
import { useCallbackTools } from "#renderer/services/daemon/hooks/useCallbackTools.js";
import { formatCount, quantity } from "#renderer/lib/wire/figures.js";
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
import { nativeProviderOf } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { DefinitionDraft } from "../draft.js";

/** The provider's defaults and an explicit empty allowlist have different meanings at spawn. */
export function ToolAllowlist(
  props: ToolSource & {
    readonly hasServiceAnswered: boolean;
    readonly value: string[] | null;
    readonly onChange: ((names: string[] | null) => void) | undefined;
  },
): React.JSX.Element {
  const { value } = props;
  const onChange = useDraftProviderFailure() ? undefined : props.onChange;
  const [choosing, setChoosing] = useState(false);
  const exact = value !== null && (choosing || value.length > 0);
  const selected = value ?? [];
  function toggle({ selector, alternate }: AgentToolChoice): void {
    setChoosing(true);
    const remaining = selected.filter((item) => item !== selector && item !== alternate);
    const saved = props.saved?.toolAllowlist?.find(
      (item) => item === selector || item === alternate,
    );
    onChange?.(remaining.length === selected.length ? [...selected, saved ?? selector] : remaining);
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
        <ToolChoices
          bindings={props.bindings}
          saved={props.saved}
          selected={selected}
          onToggle={onChange === undefined ? undefined : toggle}
        />
      )}
      {exact && selected.length === 0 && (
        <span className="meridian-agent-note">No tools selected</span>
      )}
    </section>
  );
}

interface ToolSource {
  readonly bindings: DefinitionDraft["bindings"];
  readonly saved: AgentDefinitionListEntry | undefined;
}

function ToolChoices(
  props: ToolSource & {
    readonly selected: readonly string[];
    readonly onToggle: ((choice: AgentToolChoice) => void) | undefined;
  },
): React.JSX.Element {
  const { selected, onToggle } = props;
  const bridge = usePlatformBridge();
  const clock = useClock();
  const providers = useProviderSections();
  const { state, read } = useWindowTriggeredRead(bridge.transportReconnect, bridge, undefined, () =>
    createMcpInventoryRead({ ...inventoryCallsOver(bridge), clock }),
  );
  const catalog = state.kind === "loaded" ? state.value : undefined;
  const missing = catalog === undefined ? 0 : missingSourceCount(catalog);
  const unavailable = catalog?.servers.some((entry) => entry.bindingStoreUnavailable) === true;
  const incomplete = catalog === undefined || missing > 0 || unavailable;
  const retry = () => read.refresh("user-request");
  const failed = state.kind !== "not-loaded" && state.retryStanding === "spent";
  const cause = catalog?.failedRoots.some((root) => root.cause === "noAccess")
    ? " · No access"
    : "";
  const nativeProvider = nativeProviderOf(props.saved);
  const context = useMemo<AgentToolContext>(
    () => ({
      providers: props.bindings.flatMap((binding) =>
        binding?.providerName === undefined ? [] : [binding.providerName],
      ),
      ...(nativeProvider === undefined ? {} : { nativeProvider }),
      servers: catalog?.servers.map(bindingOf) ?? [],
      serversComplete: !incomplete,
      saved: props.saved?.toolAllowlist ?? [],
    }),
    [props.bindings, props.saved, nativeProvider, catalog, incomplete],
  );
  const callbacks = useCallbackTools(bridge, clock, state.kind !== "not-loaded", context);
  const choices = callbacks.choices?.filter((entry) => entry.standing !== "saved") ?? [];
  const savedLabels = new Map(
    callbacks.choices
      ?.filter((entry) => entry.standing === "saved")
      .map((entry) => [entry.selector, entry.label]),
  );
  const checked = new Set(selected);
  const known = new Set(
    choices.flatMap(({ selector, alternate }) =>
      alternate === undefined ? [selector] : [selector, alternate],
    ),
  );
  const unlisted = [...checked].filter((name) => !known.has(name));
  function choice(entry: AgentToolChoice): React.ReactNode {
    const { selector, alternate, label } = entry;
    const active = checked.has(selector) || (alternate !== undefined && checked.has(alternate));
    if (onToggle === undefined) return active ? <span key={selector}>{label}</span> : null;
    return (
      <label className="meridian-agent-inline" key={selector}>
        <input
          type="checkbox"
          checked={active}
          disabled={!active && entry.standing === "incomplete"}
          onChange={() => onToggle(entry)}
        />
        {label}
      </label>
    );
  }
  return (
    <div className="meridian-agent-stack">
      <strong>Tool servers and callback tools</strong>
      {incomplete && !failed && <LoadingNotice title="Loading…" clock={clock} />}
      <div className="meridian-agent-tool-options">
        {choices
          .filter((item) => item.provider === undefined && item.callback === undefined)
          .map(choice)}
      </div>
      {failed && (
        <CatalogFailure
          words={
            state.kind === "failed"
              ? refusedActWords("load tool servers", state.refusal)
              : missing > 0
                ? `Couldn't load ${quantity(missing, "tool server source")}${cause}`
                : "Couldn't load tool server bindings"
          }
          retry={retry}
        />
      )}
      {state.kind !== "not-loaded" && <CallbackTools reading={callbacks} renderChoice={choice} />}
      {providers.map((provider) => {
        const tools = choices.filter(
          (tool) =>
            tool.provider === provider.provider &&
            (onToggle !== undefined || checked.has(tool.selector)),
        );
        return tools.length === 0 ? null : (
          <div className="meridian-agent-stack" key={provider.provider}>
            <strong>{provider.name}</strong>
            <div className="meridian-agent-tool-options" role="group" aria-label={provider.name}>
              {tools.map(choice)}
            </div>
          </div>
        );
      })}
      {unlisted.length > 0 && (
        <div className="meridian-agent-stack">
          <span className="meridian-agent-warning">
            {callbacks.choices === undefined || incomplete
              ? "Saved tools not checked yet"
              : props.saved?.nativeProvider !== undefined
                ? "Other saved rules"
                : "No longer listed · still saved"}
          </span>
          <div className="meridian-agent-tool-options">
            {callbacks.choices !== undefined &&
              unlisted.map((selector, index) =>
                choice({
                  selector,
                  standing: "saved",
                  label: `${savedLabels.get(selector) ?? "Tool"} · ${formatCount(index + 1)}`,
                }),
              )}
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
