import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import type { SettingsControl } from "#renderer/features/settings/types.js";
import { useRef, useState } from "react";
import { ATTENTION_DELIVERY_SECRET_MAX_LEN } from "@ai-sidekicks/contracts/attention";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { refusalWords } from "../outcome.js";

/** A masked, write-only input. Only the service's public description is drawn after saving. */
export function DeliverySecret(props: {
  readonly control: SettingsControl;
  readonly saved: string | null;
  readonly disabled: boolean;
  readonly save: (secret: string) => Promise<ExtendedRefusal | undefined>;
  readonly remove: () => Promise<ExtendedRefusal | undefined>;
}): React.JSX.Element {
  const input = useRef<HTMLInputElement>(null);
  const [replacing, setReplacing] = useState(false);
  const [pending, setPending] = useState(false);
  const [refusal, setRefusal] = useState<ExtendedRefusal>();
  const disabled = props.disabled || pending;
  async function submit(change: () => Promise<ExtendedRefusal | undefined>): Promise<void> {
    setPending(true);
    setRefusal(undefined);
    const refused = await change();
    setRefusal(refused);
    setPending(false);
    if (!refused) setReplacing(false);
  }
  return (
    <div
      className="meridian-delivery-field"
      {...settingsControlAnchor(props.control)}
      tabIndex={-1}
    >
      {props.saved === null || replacing ? (
        <form
          className="meridian-delivery-fields"
          onSubmit={(event) => {
            event.preventDefault();
            void submit(() => props.save(takeWriteOnlyValue(input.current)));
          }}
        >
          <label className="meridian-delivery-field">
            {props.control.label}
            <input
              ref={input}
              type="password"
              className="meridian-form__input"
              required
              disabled={disabled}
              maxLength={ATTENTION_DELIVERY_SECRET_MAX_LEN}
              autoComplete="off"
              spellCheck={false}
            />
          </label>
          <button
            type="submit"
            className="meridian-settings-page__action meridian-action-button"
            disabled={disabled}
          >
            Save
          </button>
          {props.saved !== null && (
            <button
              type="button"
              className="meridian-settings-page__action meridian-action-button"
              disabled={pending}
              onClick={() => {
                takeWriteOnlyValue(input.current);
                setReplacing(false);
                setRefusal(undefined);
              }}
            >
              Cancel
            </button>
          )}
        </form>
      ) : (
        <div className="meridian-delivery-fields">
          <span className="meridian-delivery-field">
            {props.control.label}
            <span>{props.saved}</span>
          </span>
          <button
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={disabled}
            onClick={() => {
              setRefusal(undefined);
              setReplacing(true);
            }}
          >
            Replace
          </button>
          <button
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={disabled}
            onClick={() => void submit(props.remove)}
          >
            Remove
          </button>
        </div>
      )}
      {refusal && (
        <AnnouncedLine
          element="p"
          politeness="assertive"
          className="meridian-settings-page__state meridian-settings-page__state--failed"
          words={refusalWords(refusal)}
          attempt={refusal}
        />
      )}
      <p className="meridian-settings-page__aside">{props.control.hint}</p>
    </div>
  );
}
