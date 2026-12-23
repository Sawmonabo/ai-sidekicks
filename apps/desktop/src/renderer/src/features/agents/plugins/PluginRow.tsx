import { useRef, useState } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { carriedCounts, type ListedPlugin, type PluginChangeReply } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginPanel } from "./PluginPanel.js";
import type { PluginChange } from "./PluginQuestion.js";

/** One plugin with its own details and in-place questions. Broken installations remain removable. */
export function PluginRow({
  plugin,
  failure,
  checking,
  onDismiss,
  onSettled,
}: {
  readonly plugin: ListedPlugin;
  readonly failure: ExtendedRefusal | undefined;
  readonly checking: boolean;
  readonly onDismiss: () => void;
  readonly onSettled: (reply: PluginChangeReply) => void;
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
    if (failure) onDismiss();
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
              {plugin.accountScoped && " · Signed-in account only"}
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
                  disabled={checking || change !== undefined}
                  aria-label={`Options for ${plugin.displayName}`}
                  onClick={() => ask("options")}
                >
                  Options
                </button>
              )}
              <button
                type="button"
                className="meridian-disclosure-trigger"
                disabled={checking || change !== undefined}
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
              disabled={checking || change !== undefined}
              aria-label={`Install ${plugin.displayName}`}
              onClick={() => ask("install")}
            >
              Install
            </button>
          )}
        </div>
      </div>
      {plugin.loadError && <LoadError reason={plugin.loadError} />}
      {failure && (
        <PluginRefusal refusal={failure} onDismiss={checking || change ? undefined : onDismiss} />
      )}
      {checking && (
        <span className="meridian-plugins__note">
          Changes are paused until the installed plugins load.
        </span>
      )}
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
          checking={checking}
          onCancel={() => {
            if (failure && !checking) onDismiss();
            setChange(undefined);
            disclosure.current?.focus();
          }}
          onSettled={(reply) => {
            if (reply.status === "served") {
              setChange(undefined);
              if (change === "options") setReceipt("Options saved");
              disclosure.current?.focus();
            }
            onSettled(reply);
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
