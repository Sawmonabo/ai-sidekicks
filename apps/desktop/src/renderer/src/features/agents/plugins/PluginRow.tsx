import { useRef, useState } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { carriedCounts, type ListedPlugin, type PluginSubmission } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginPanel } from "./PluginPanel.js";
import type { PluginChange } from "./PluginQuestion.js";

/** One plugin with its own details and in-place questions. Broken installations remain removable. */
export function PluginRow({
  plugin,
  revision,
  failure,
  submission,
  onDismiss,
}: {
  readonly plugin: ListedPlugin;
  readonly revision: number;
  readonly failure: ExtendedRefusal | undefined;
  readonly submission: PluginSubmission;
  readonly onDismiss: () => void;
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
  const { checking, pending } = submission;
  const disabled = checking || pending || change !== undefined;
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
                  disabled={disabled}
                  aria-label={`Options for ${plugin.displayName}`}
                  onClick={() => ask("options")}
                >
                  Options
                </button>
              )}
              <button
                type="button"
                className="meridian-disclosure-trigger"
                disabled={disabled}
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
              disabled={disabled}
              aria-label={`Install ${plugin.displayName}`}
              onClick={() => ask("install")}
            >
              Install
            </button>
          )}
        </div>
      </div>
      {plugin.loadError && <LoadError reason={plugin.loadError} />}
      {failure && <PluginRefusal refusal={failure} onDismiss={disabled ? undefined : onDismiss} />}
      {pending && !change && <span className="meridian-plugins__note">Applying changes…</span>}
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
          key={Number(plugin.installed)}
          plugin={plugin}
          revision={revision}
          expanded={expanded}
          change={change}
          submission={submission}
          onCancel={() => {
            if (failure && !checking) onDismiss();
            setChange(undefined);
            disclosure.current?.focus();
          }}
          onSaved={() => {
            setChange(undefined);
            if (change === "options") setReceipt("Options saved");
            disclosure.current?.focus();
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
