import { useId, useLayoutEffect, useRef } from "react";
import { AttachWarning } from "#renderer/components/AttachConfirm/AttachWarning.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useCloneRepository, type CloneRepositoryOptions } from "../hooks/useCloneRepository.js";
import "./CloneRepositoryForm.css";

/** Confirming a clone trusts the new folder. The chooser changes its parent for this clone only. */
export function CloneRepositoryForm(
  props: CloneRepositoryOptions & { readonly onCancel: () => void },
): React.JSX.Element {
  const clone = useCloneRepository(props);
  const warningId = useId();
  const field = useRef<HTMLInputElement>(null);
  useLayoutEffect(() => {
    field.current?.focus();
  }, []);
  return (
    <form
      className="meridian-clone-form"
      aria-label="Clone repository"
      onSubmit={(event) => {
        event.preventDefault();
        clone.start();
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          props.onCancel();
        }
      }}
    >
      <label>
        Repository URL
        <input
          ref={field}
          type="text"
          spellCheck={false}
          autoComplete="off"
          className="meridian-form__input meridian-form__input--wire"
          value={clone.url}
          disabled={clone.isBusy}
          onChange={(event) => {
            clone.changeUrl(event.target.value);
          }}
        />
      </label>
      <div className="meridian-clone-form__destination">
        {clone.destination === undefined ? null : (
          <span>
            Clones into <WireFigure value={clone.destination} />
          </span>
        )}
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={clone.isBusy}
          onClick={clone.chooseFolder}
        >
          Change…
        </button>
      </div>
      <AttachWarning id={warningId} count={1} />
      {clone.failure === undefined ? null : (
        <InlineRefusal
          code="clone-refused"
          detail={clone.failure}
          onTryAgain={clone.readAgain}
          isQuiet
        />
      )}
      <div className="meridian-clone-form__actions">
        <button type="button" className="meridian-clickable-word" onClick={props.onCancel}>
          Cancel
        </button>
        <button
          type="submit"
          aria-describedby={warningId}
          className="meridian-action-button meridian-action-button--regular meridian-action-button--raised"
          disabled={clone.isBusy || clone.url.length === 0 || clone.destination === undefined}
        >
          Clone
        </button>
      </div>
    </form>
  );
}
