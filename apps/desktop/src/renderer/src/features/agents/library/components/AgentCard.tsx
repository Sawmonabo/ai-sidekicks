import { refusedActWords } from "#renderer/lib/code-words.js";
import { useState } from "react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import { AgentIdentity } from "#renderer/components/AgentIdentity/AgentIdentity.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { ProjectVisibility } from "#renderer/registries/screens/ProjectVisibility.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { formatCompactCount, formatRelativeTime, quantity } from "#renderer/lib/wire/figures.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { saveDefinition } from "#renderer/services/daemon/definitions.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { definitionSelection } from "../../definitions/selection.js";
import { DeleteQuestion } from "../../components/DeleteQuestion.js";
import {
  explicitModelOf,
  nativeProviderOf,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { definitionPath } from "../view.js";

/** The editor opens from the entire card, except the actions and export checkbox. */
export function AgentCard(props: {
  readonly entry: AgentDefinitionListEntry;
  readonly usage: number | undefined;
  readonly lastUsed: string | undefined;
  readonly now: number;
  readonly active: boolean;
  readonly selected: boolean | undefined;
  readonly asking: AgentDefinitionListEntry | undefined;
  readonly busy: boolean;
  readonly onBusy: (busy: boolean) => void;
  readonly onDelete: (ask: boolean) => void;
  readonly onOpen: () => void;
  readonly onFocus: () => void;
  readonly onDuplicate: (() => void) | undefined;
  readonly onExport: () => void;
  readonly onSelect: (range: boolean) => void;
}): React.JSX.Element {
  const { entry, busy, usage, lastUsed } = props;
  const providers = useProviderSections();
  const bridge = usePlatformBridge();
  const [failure, setFailure] = useState<string>();
  const binding = entry.bindings.default;
  const canDelete = entry.origin !== "plugin";
  const allowlist = entry.toolAllowlist;
  const origin = catalogOrigin(entry, providers);
  const identity = <AgentIdentity definition={entry} origin={origin} />;
  const label =
    binding.providerName === undefined
      ? `${binding.unsupportedProviderName} · not supported here`
      : providerNameOf(providers, binding.providerName);
  async function reattach(): Promise<void> {
    if (!bridge.native.showOpenDialog) return;
    const selected = definitionSelection(entry);
    props.onBusy(true);
    setFailure(undefined);
    try {
      const file = (await bridge.native.showOpenDialog({ purpose: "importFile" })).refs[0];
      if (file === undefined) return;
      const result = await saveDefinition(bridge, {
        update: {
          ...selected,
          reattachFilePath: file.ref,
        },
      });
      if (result.status === "committedWithoutDetails")
        setFailure("Couldn't load the reattached Sidekick · Check the library");
      else if (result.status === "refused")
        setFailure(refusedActWords("reattach " + entry.name, result.refusal));
    } catch (error) {
      setFailure(refusedActWords("choose a file", normalizeWireRejection("file-chooser", error)));
    } finally {
      props.onBusy(false);
    }
  }

  return (
    <li className="meridian-agent-card" data-selected={props.selected}>
      {entry.orphaned ? (
        <>
          {identity}
          <code>{definitionPath(entry)}</code>
        </>
      ) : (
        <>
          <div className="meridian-agent-inline">
            {props.selected !== undefined && (
              <input
                type="checkbox"
                checked={props.selected}
                disabled={busy}
                readOnly
                tabIndex={-1}
                aria-label={`Select ${entry.name}`}
                onClick={(event) => props.onSelect(event.shiftKey)}
              />
            )}
            <button
              type="button"
              data-open-agent={entry.definitionId}
              className="meridian-agent-card-open"
              tabIndex={props.active ? 0 : -1}
              aria-pressed={props.selected}
              onFocus={props.onFocus}
              disabled={busy}
              onClick={(event) =>
                props.selected === undefined ? props.onOpen() : props.onSelect(event.shiftKey)
              }
              onKeyDown={(event) => {
                if (
                  props.selected !== undefined &&
                  event.shiftKey &&
                  !event.ctrlKey &&
                  !event.metaKey &&
                  !event.altKey &&
                  (event.key === " " || event.key === "Enter")
                ) {
                  event.preventDefault();
                  if (!event.repeat) props.onSelect(true);
                  return;
                }
                if (
                  event.key === "Delete" &&
                  canDelete &&
                  !busy &&
                  props.selected === undefined &&
                  props.asking === undefined
                ) {
                  event.preventDefault();
                  props.onDelete(true);
                }
              }}
            >
              {identity}
            </button>
          </div>
          <div className="meridian-agent-inline">
            <span className="meridian-agent-chip">
              {label}
              {binding.providerName === undefined
                ? null
                : " · " + (explicitModelOf(binding, nativeProviderOf(entry)) ?? "Default")}
              {binding.providerName !== undefined && binding.largerWindow !== undefined
                ? " · " + formatCompactCount(binding.largerWindow)
                : null}
            </span>
            {binding.effort !== null && (
              <span className="meridian-agent-chip">{effortWord(binding.effort)}</span>
            )}
            <span
              className="meridian-agent-tools"
              data-setting={
                allowlist === null ? "default" : allowlist.length === 0 ? "none" : "exact"
              }
            >
              {allowlist === null
                ? "Provider defaults"
                : allowlist.length === 0
                  ? "No tools"
                  : quantity(allowlist.length, "tool")}
            </span>
          </div>
          <div className="meridian-agent-card-meta">
            {entry.bindings.overrides.map((override) => (
              <span key={override.providerName ?? override.unsupportedProviderName}>
                Also on{" "}
                {override.providerName === undefined
                  ? `${override.unsupportedProviderName} · not supported here`
                  : providerNameOf(providers, override.providerName)}
              </span>
            ))}
            {usage !== undefined && usage > 0 && <span>Used by {quantity(usage, "workflow")}</span>}
            {lastUsed !== undefined && (
              <span>Last used {formatRelativeTime(lastUsed, props.now)}</span>
            )}
            {entry.disabledInProvider && (
              <span>
                Off in{" "}
                {entry.originProvider === undefined
                  ? label
                  : providerNameOf(providers, entry.originProvider)}
              </span>
            )}
            <ProjectVisibility exceptions={entry.projectVisibility} />
            {entry.loadErrors.map((error) => (
              <span key={error.provider}>
                {providerNameOf(providers, error.provider)} · Didn't load · {error.reason}
              </span>
            ))}
          </div>
        </>
      )}
      {failure !== undefined && <CatalogFailure words={failure} />}
      {props.asking !== undefined ? (
        <DeleteQuestion
          entry={props.asking}
          current={entry}
          onBusy={props.onBusy}
          busy={busy}
          onCancel={() => props.onDelete(false)}
          onDeleted={() => props.onDelete(false)}
        />
      ) : (
        (props.selected === undefined || entry.orphaned) && (
          <div className="meridian-agent-inline meridian-agent-card-actions">
            {entry.orphaned ? (
              bridge.native.showOpenDialog && (
                <button
                  type="button"
                  disabled={busy}
                  className="meridian-link-button"
                  onClick={() => {
                    void reattach();
                  }}
                >
                  Reattach…
                </button>
              )
            ) : (
              <>
                {props.onDuplicate !== undefined && (
                  <button
                    type="button"
                    disabled={busy}
                    className="meridian-clickable-word"
                    onClick={props.onDuplicate}
                  >
                    Duplicate
                  </button>
                )}
                <button
                  type="button"
                  disabled={busy}
                  className="meridian-clickable-word"
                  onClick={props.onExport}
                >
                  Export
                </button>
              </>
            )}
            {canDelete && (
              <button
                type="button"
                aria-label={`${entry.orphaned ? "Discard" : "Delete"} ${entry.name}`}
                disabled={busy}
                className="meridian-clickable-word"
                onClick={() => props.onDelete(true)}
              >
                {entry.orphaned ? "Discard" : "Delete"}
              </button>
            )}
          </div>
        )
      )}
    </li>
  );
}
