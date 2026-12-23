import { useRef, useState, type ReactNode } from "react";
import type { PluginOption, PluginSummary } from "@ai-sidekicks/contracts/plugin";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import type { PluginChangeReply } from "./catalog.js";

const verbs = {
  install: { confirm: "Install", busy: "Installing…" },
  remove: { confirm: "Remove", busy: "Removing…" },
  options: { confirm: "Save", busy: "Saving…" },
} as const;

/** One in-place change, canceled without sending any values to the service. */
export type PluginChange = keyof typeof verbs;

/** Keep typed answers in the form only. Unchanged fields never replace a saved value. */
export function PluginQuestion({
  plugin,
  change,
  checking,
  options,
  onCancel,
  onSettled,
  children,
}: {
  readonly plugin: PluginSummary;
  readonly change: PluginChange;
  readonly checking: boolean;
  readonly options: readonly PluginOption[] | undefined;
  readonly onCancel: () => void;
  readonly onSettled: (reply: PluginChangeReply) => void;
  readonly children: ReactNode;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const { provider, id, displayName } = plugin;
  const name = useProviderName(provider);
  const fields = useRef(new Map<string, HTMLInputElement>());
  const [pending, setPending] = useState(false);
  const confirmation = useInlineConfirm(() => {
    if (!pending) onCancel();
  });

  async function submit(form: HTMLFormElement): Promise<void> {
    if (pending || checking || options === undefined) return;
    const values = enteredOptions(fields.current, options);
    setPending(true);
    const result =
      change === "remove"
        ? await callDaemon(bridge, "plugin.uninstall", { provider, id })
        : change === "options"
          ? await callDaemon(bridge, "plugin.options.update", { provider, id, values })
          : await callDaemon(bridge, "plugin.install", {
              provider,
              id,
              ...(options.length ? { options: values } : {}),
            });
    setPending(false);
    if (result.status === "refused") {
      onSettled(result);
      return;
    }
    form.reset();
    onSettled({
      status: "served",
      value:
        "plugin" in result.value ? result.value.plugin : change === "remove" ? undefined : plugin,
    });
  }

  const question =
    change === "install"
      ? "This plugin can run commands on this computer. Install only plugins you trust."
      : change === "remove"
        ? `Remove ${displayName}?`
        : `Options for ${displayName}`;
  const impact = plugin.accountScoped
    ? `This changes ${name} in the terminal and on the signed-in account. Other accounts keep their own plugins.`
    : `This changes ${name} in the terminal and on all its accounts in Sidekicks.`;
  return (
    <div {...confirmation} className="meridian-plugins__panel">
      <form
        className="meridian-plugins__form"
        autoComplete="off"
        aria-label={`${verbs[change].confirm} ${displayName}`}
        onSubmit={(event) => {
          event.preventDefault();
          void submit(event.currentTarget);
        }}
      >
        <AnnouncedLine element="div" words={`${question} ${impact}`} politeness="polite">
          {question}
          <div className="meridian-plugins__note">{impact}</div>
        </AnnouncedLine>
        {children}
        {options?.map((option) => (
          <label key={option.key} className="meridian-form__field">
            <span>
              {option.title}
              {option.isRequired && <span className="meridian-plugins__note"> · Required</span>}
              {change === "options" && (
                <span className="meridian-plugins__note">
                  {" "}
                  · {option.isSet ? "Set" : "Not set"}
                </span>
              )}
            </span>
            {option.description && (
              <span className="meridian-plugins__note">{option.description}</span>
            )}
            <input
              ref={(element) => {
                if (element === null) fields.current.delete(option.key);
                else fields.current.set(option.key, element);
              }}
              className="meridian-form__input"
              type={option.isSensitive ? "password" : "text"}
              placeholder={option.isSet ? "Leave blank to keep the current value" : undefined}
              required={option.isRequired && !option.isSet}
              autoComplete="off"
              spellCheck={false}
              disabled={pending}
            />
          </label>
        ))}
        <div className="meridian-plugins__actions">
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={pending}
            onClick={onCancel}
          >
            Cancel
          </button>
          {options && (
            <button
              type="submit"
              className={`meridian-action-button meridian-action-button--compact meridian-action-button--raised${change === "remove" ? " meridian-action-button--destructive" : ""}`}
              disabled={pending || checking}
            >
              {pending ? verbs[change].busy : verbs[change].confirm}
            </button>
          )}
        </div>
      </form>
    </div>
  );
}

function enteredOptions(
  fields: ReadonlyMap<string, HTMLInputElement>,
  options: readonly PluginOption[],
): Record<string, string> {
  const entries: [string, string][] = [];
  for (const option of options) {
    const input = fields.get(option.key);
    if (!input) continue;
    const value = option.isSensitive ? takeWriteOnlyValue(input) : input.value;
    if (value) entries.push([option.key, value]);
  }
  return Object.fromEntries(entries);
}
