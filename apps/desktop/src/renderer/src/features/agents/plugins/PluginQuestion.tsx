import { useCallback, useRef, useState, type ReactNode } from "react";
import type { PluginOption, PluginSummary } from "@ai-sidekicks/contracts/plugin";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import type { PluginChangeReply, PluginSubmission } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";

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
  submission,
  options,
  onCancel,
  onSaved,
  children,
}: {
  readonly plugin: PluginSummary;
  readonly change: PluginChange;
  readonly submission: PluginSubmission;
  readonly options: readonly PluginOption[] | undefined;
  readonly onCancel: () => void;
  readonly onSaved: () => void;
  readonly children: ReactNode;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const { provider, id, revision, displayName } = plugin;
  const name = useProviderName(provider);
  // Keep typed values in their inputs if a refresh cannot fetch the option list.
  const [lastFields, keepFields] = useState(options);
  if (change !== "remove" && options && options !== lastFields) keepFields(options);
  const fields = useRef(new Map<string, HTMLInputElement>());
  const { pending, checking, refusal, registerQuestion, position } = submission;
  const register = useCallback(
    (form: HTMLFormElement | null) => (form ? registerQuestion(id, position) : undefined),
    [id, position, registerQuestion],
  );
  const confirmation = useInlineConfirm(() => {
    if (!pending) onCancel();
  });

  async function send(answers: readonly PluginOption[]): Promise<PluginChangeReply> {
    const values = enteredOptions(fields.current, answers);
    const result =
      change === "remove"
        ? await callDaemon(bridge, "plugin.uninstall", { provider, id, revision })
        : change === "options"
          ? await callDaemon(bridge, "plugin.options.update", { provider, id, revision, values })
          : await callDaemon(bridge, "plugin.install", {
              provider,
              id,
              revision,
              ...(answers.length ? { options: values } : {}),
            });
    if (result.status === "refused") return result;
    return {
      status: "served",
      value:
        "plugin" in result.value ? result.value.plugin : change === "remove" ? undefined : plugin,
    };
  }

  async function submit(form: HTMLFormElement): Promise<void> {
    if (pending || checking || options === undefined) return;
    if (await submission.submit(() => send(options))) {
      form.reset();
      onSaved();
    }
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
    <div {...confirmation} className="meridian-plugins__panel" data-change={change}>
      <form
        ref={register}
        className="meridian-plugins__form"
        autoComplete="off"
        aria-label={`${verbs[change].confirm} ${displayName}`}
        onSubmit={(event) => {
          event.preventDefault();
          void submit(event.currentTarget);
        }}
      >
        <AnnouncedLine element="div" words={`${question} ${impact}`} politeness="polite">
          <strong>{question}</strong>
          <div className="meridian-plugins__note">{impact}</div>
        </AnnouncedLine>
        {children}
        {(options ?? lastFields)?.map((option) => (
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
              disabled={pending || !options}
            />
          </label>
        ))}
        {refusal && <PluginRefusal refusal={refusal} />}
        <div className="meridian-plugins__actions">
          <button
            className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
            type="button"
            disabled={pending}
            onClick={onCancel}
          >
            Cancel
          </button>
          {options && (
            <button
              type="submit"
              className={`meridian-action-button meridian-action-button--compact ${
                change === "remove"
                  ? "meridian-action-button--raised meridian-action-button--destructive"
                  : pending || checking
                    ? "meridian-action-button--raised"
                    : "meridian-accent-fill"
              }`}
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
