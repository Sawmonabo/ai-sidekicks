import { useRef, useState } from "react";
import type { PluginSummary } from "@ai-sidekicks/contracts/plugin";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { carriedCounts, type ListedPlugin } from "./catalog.js";
import { PluginPanel } from "./PluginPanel.js";
import type { PluginChange } from "./PluginQuestion.js";

/** One plugin with its own details and in-place questions. Broken installations remain removable. */
export function PluginRow({
  plugin,
  onChanged,
}: {
  readonly plugin: ListedPlugin;
  readonly onChanged: (result: PluginSummary | undefined) => void;
}): React.JSX.Element {
  const [expanded, setExpanded] = useState(false);
  const [change, setChange] = useState<PluginChange>();
  const [receipt, setReceipt] = useState<string>();
  const disclosure = useRef<HTMLButtonElement>(null);
  // A terminal change while this window was away can invalidate the open question.
  if (change && (change === "install" ? plugin.installed : !plugin.installed)) {
    setChange(undefined);
  }
  if (receipt && !plugin.installed) setReceipt(undefined);
  const counts = carriedCounts(plugin);
  const ask = (action: PluginChange): void => {
    setChange(action);
    setReceipt(undefined);
  };
  return (
    <li className="meridian-plugins__row">
      <div className="meridian-plugins__line">
        <button
          type="button"
          ref={disclosure}
          className="meridian-plugins__summary"
          aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}
        >
          <Glyph name={expanded ? "chevron-down" : "chevron-right"} />
          <span className="meridian-plugins__copy">
            <strong>{plugin.displayName}</strong>
            {plugin.description && <span>{plugin.description}</span>}
            <span className="meridian-plugins__note">
              {plugin.marketplace}
              {counts && ` · ${counts}`}
            </span>
          </span>
        </button>
        <div className="meridian-plugins__actions">
          {plugin.installed ? (
            <>
              {plugin.loadError ? (
                <span className="meridian-plugins__error">Didn't load</span>
              ) : (
                <span className="meridian-plugins__note">Installed</span>
              )}
              {plugin.hasOptions && (
                <button
                  type="button"
                  className="meridian-disclosure-trigger"
                  disabled={change !== undefined}
                  aria-label={`Options for ${plugin.displayName}`}
                  onClick={() => ask("options")}
                >
                  Options
                </button>
              )}
              <button
                type="button"
                className="meridian-disclosure-trigger"
                disabled={change !== undefined}
                aria-label={`Remove ${plugin.displayName}`}
                onClick={() => ask("remove")}
              >
                Remove
              </button>
            </>
          ) : (
            <button
              className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
              type="button"
              disabled={change !== undefined}
              aria-label={`Install ${plugin.displayName}`}
              onClick={() => ask("install")}
            >
              Install
            </button>
          )}
        </div>
      </div>
      {plugin.loadError && <LoadError reason={plugin.loadError} />}
      {receipt && (
        <AnnouncedLine
          element="div"
          className="meridian-plugins__note"
          words={receipt}
          politeness="polite"
        />
      )}
      {(expanded || change !== undefined) && (
        <PluginPanel
          plugin={plugin}
          expanded={expanded}
          change={change}
          onCancel={() => {
            setChange(undefined);
            disclosure.current?.focus();
          }}
          onChanged={(result) => {
            setChange(undefined);
            if (change === "options") setReceipt("Options saved");
            disclosure.current?.focus();
            onChanged(result);
          }}
        />
      )}
    </li>
  );
}

function LoadError({ reason }: { readonly reason: string }): React.JSX.Element {
  const clipboardCopy = useClipboardCopy({ text: reason });
  return (
    <div className="meridian-plugins__line">
      <AnnouncedLine
        element="div"
        className="meridian-plugins__error"
        words={reason}
        politeness="assertive"
      />
      <CopyButton label="Copy error" clipboardCopy={clipboardCopy} />
    </div>
  );
}
