import { useRef, useState } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import type { ListedPlugin, PluginSubmission } from "./catalog.js";
import { usePluginDetails } from "./hooks/usePluginDetails.js";
import { PluginPanel } from "./PluginPanel.js";
import type { PluginChange } from "./PluginQuestion.js";

/** One plugin with its own details and in-place questions. Broken installations remain removable. */
export function PluginRow({
  plugin,
  revision,
  position,
  total,
  submission,
  onDismiss,
}: {
  readonly plugin: ListedPlugin;
  readonly revision: number;
  readonly position: number;
  readonly total: number;
  readonly submission: PluginSubmission;
  readonly onDismiss: () => void;
}): React.JSX.Element {
  const [expanded, setExpanded] = useState(false);
  const [question, setQuestion] = useState<{ change: PluginChange; revision: string }>();
  const change = question?.change;
  const [receipt, setReceipt] = useState<string>();
  const disclosure = useRef<HTMLButtonElement>(null);
  // A terminal change while this window was away can invalidate the open question.
  if (
    question &&
    (question.revision !== plugin.revision ||
      (change === "install" ? plugin.installed : !plugin.installed))
  ) {
    setQuestion(undefined);
  }
  if (receipt && !plugin.installed) setReceipt(undefined);
  const { checking, pending } = submission;
  const disabled = checking || pending || change !== undefined;
  const { details, counts, observe } = usePluginDetails(
    plugin,
    revision,
    expanded || change === "install",
  );
  const ask = (action: PluginChange): void => {
    onDismiss();
    setQuestion({ change: action, revision: plugin.revision });
    setReceipt(undefined);
  };
  return (
    <li
      className="meridian-plugins__row"
      ref={observe}
      aria-posinset={position + 1}
      aria-setsize={total}
    >
      <div className="meridian-plugins__line">
        <button
          type="button"
          ref={disclosure}
          className="meridian-plugins__summary"
          aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}
        >
          <span className="meridian-plugins__name">
            <strong>{plugin.displayName}</strong>
            <Glyph name={expanded ? "chevron-down" : "chevron-right"} />
          </span>
          {plugin.description && (
            <span className="meridian-plugins__description">{plugin.description}</span>
          )}
          <span className="meridian-plugins__metadata">
            <code>{plugin.marketplace}</code>
            {counts && <span>{counts}</span>}
            {plugin.accountScoped && <span>Signed-in account only</span>}
          </span>
        </button>
        <div className="meridian-plugins__actions">
          {plugin.installed ? (
            <>
              {plugin.loadError ? (
                <span className="meridian-plugins__error">Didn't load</span>
              ) : (
                <span className="meridian-plugins__installed">
                  <Glyph name="check" /> Installed
                </span>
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
      {pending && !change && <span className="meridian-plugins__note">Applying changes…</span>}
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
          details={details}
          revision={revision}
          expanded={expanded}
          change={change}
          submission={submission}
          onCancel={() => {
            if (!checking) onDismiss();
            setQuestion(undefined);
            disclosure.current?.focus();
          }}
          onSaved={() => {
            setQuestion(undefined);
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
