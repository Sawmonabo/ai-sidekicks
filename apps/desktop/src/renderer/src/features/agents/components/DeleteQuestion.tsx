import { refusedActWords } from "#renderer/lib/code-words.js";
import { useCallback, useState } from "react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { readDefinitions } from "#renderer/services/daemon/definitions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { definitionChanged, definitionSelection } from "../definitions/selection.js";
import { definitionPath } from "../library/view.js";

/** Keep the selection that opened the question through the workflow read and deletion. */
export function DeleteQuestion(props: {
  readonly entry: AgentDefinitionListEntry;
  readonly current: AgentDefinitionListEntry | undefined;
  readonly onCancel: () => void;
  readonly onDeleted: () => void;
  readonly onBusy: (busy: boolean) => void;
  readonly busy: boolean;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const providers = useProviderSections();
  const { busy, current, entry } = props;
  const changed = definitionChanged(entry, current);
  const [failure, setFailure] = useState<string>();
  const confirm = useInlineConfirm(() => {
    if (!busy) props.onCancel();
  }, "last-button");
  const read = useCallback((signal: AbortSignal) => readDefinitions(bridge, signal), [bridge]);
  const { reply, retry } = useDaemonRead(entry.orphaned ? undefined : read);
  const usage =
    reply?.status === "served" ? reply.value.workflowUsage?.[entry.definitionId] : undefined;
  const source =
    entry.originProvider === undefined
      ? undefined
      : providerNameOf(providers, entry.originProvider);

  async function remove(): Promise<void> {
    if (busy || changed) return;
    props.onBusy(true);
    setFailure(undefined);
    const result = await callDaemon(bridge, "agent.definition.delete", definitionSelection(entry));
    props.onBusy(false);
    if (result.status === "refused")
      setFailure(
        refusedActWords((entry.orphaned ? "discard " : "delete ") + entry.name, result.refusal),
      );
    else props.onDeleted();
  }

  return (
    <div className="meridian-agent-question" role="group" {...confirm}>
      {entry.orphaned ? (
        <strong>Discard the saved settings for {entry.name}?</strong>
      ) : (
        <>
          <strong>Delete “{entry.name}”?</strong>
          <span>
            Running sessions keep their settings
            {usage === undefined || usage === 0
              ? null
              : ` · ${quantity(usage, "workflow")} will refuse to run next time`}
          </span>
          {source !== undefined && (
            <span>
              This deletes {definitionPath(entry)} · {source} will lose the sidekick too
              {entry.scope === "project" && " · The change will show in the repository"}
            </span>
          )}
          {entry.memoryPath !== undefined && <span>Its memory stays in {entry.memoryPath}</span>}
        </>
      )}
      {reply?.status === "refused" && (
        <CatalogFailure
          words={refusedActWords("load workflow count", reply.refusal)}
          retry={retry}
        />
      )}
      {changed ? (
        <CatalogFailure words="Sidekick changed · Check the latest version" />
      ) : (
        failure !== undefined && <CatalogFailure words={failure} />
      )}
      <div className="meridian-agent-inline">
        <button
          type="button"
          className="meridian-action-button meridian-action-button--compact meridian-action-button--destructive"
          disabled={busy || changed || (!entry.orphaned && reply === undefined)}
          onClick={() => {
            void remove();
          }}
        >
          {entry.orphaned ? "Discard" : "Delete"}
        </button>
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={busy}
          onClick={props.onCancel}
        >
          Keep
        </button>
      </div>
    </div>
  );
}
