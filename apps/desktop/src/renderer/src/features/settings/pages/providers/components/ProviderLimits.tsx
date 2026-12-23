import { useState, type ReactNode } from "react";
import {
  PROVIDER_COMPACT_PERCENT_STEP,
  type ProviderSection,
  type ProviderUpdateRequest,
} from "@ai-sidekicks/contracts/provider/settings";
import { CompactionSlider } from "#renderer/components/CompactionSlider/CompactionSlider.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LimitField } from "#renderer/features/settings/components/LimitField.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatExactPercent } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Provider defaults for new sessions. An empty number follows the provider's own limit. */
export function ProviderLimits({ section }: { readonly section: ProviderSection }): ReactNode {
  const bridge = usePlatformBridge();
  const { provider, name, helpersAtOnce, helperDepth, autoCompactPercent } = section;
  const [preview, setPreview] = useState<number>();
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<{ limit: Limit; refusal: ExtendedRefusal }>();
  const placeholder = name + "'s own";
  const step = PROVIDER_COMPACT_PERCENT_STEP;

  async function save(limit: Limit, request: ProviderUpdateRequest): Promise<boolean> {
    setFailure(undefined);
    setSaving(true);
    const reply = await callDaemon(bridge, "provider.update", request);
    setSaving(false);
    if (reply.status === "served") return true;
    setFailure({ limit, refusal: reply.refusal });
    return false;
  }

  function refusalUnder(limit: Limit): ReactNode {
    if (failure?.limit !== limit) return null;
    const { refusal } = failure;
    return (
      <InlineRefusal
        code={refusal.code}
        detail={refusedActWords("save", refusal)}
        attempt={refusal}
        isQuiet
      />
    );
  }

  return (
    <>
      <LimitField
        control={{ id: provider + "-parallel", label: "Max parallel sidekicks" }}
        kind="parallel"
        hint="0 runs none."
        placeholder={placeholder}
        value={helpersAtOnce}
        disabled={saving}
        save={(value) => save("parallel", { provider, helpersAtOnce: value })}
      />
      {refusalUnder("parallel")}
      {helperDepth !== undefined && (
        <>
          <LimitField
            control={{ id: provider + "-depth", label: "Max sidekick depth" }}
            kind="depth"
            hint="Layers below the lead. 1 allows no nesting."
            placeholder={placeholder}
            value={helperDepth}
            disabled={saving}
            save={(value) => save("depth", { provider, helperDepth: value })}
          />
          {refusalUnder("depth")}
        </>
      )}
      {autoCompactPercent === null ? (
        <div className="meridian-provider-command__setting">
          <h4>Compact automatically</h4>
          <span className="meridian-settings-page__aside">Range opens after the first reply</span>
        </div>
      ) : (
        <div className="meridian-provider-command__setting">
          <h4>
            Compact automatically at {formatExactPercent(preview ?? autoCompactPercent.value)} full
          </h4>
          <p className="meridian-settings-page__aside">
            Mapped onto {name}&apos;s own bound. A session&apos;s own bound stays behind its context
            ring.
          </p>
          <CompactionSlider
            minimum={Math.ceil(autoCompactPercent.lowest / step) * step}
            maximum={Math.floor(autoCompactPercent.highest / step) * step}
            step={step}
            percent={preview ?? autoCompactPercent.value}
            disabled={saving}
            onPreview={setPreview}
            onCommit={(value) => {
              setPreview(undefined);
              if (value !== autoCompactPercent.value) {
                void save("compaction", { provider, autoCompactPercent: value });
              }
            }}
          />
          {refusalUnder("compaction")}
        </div>
      )}
    </>
  );
}

type Limit = "parallel" | "depth" | "compaction";
