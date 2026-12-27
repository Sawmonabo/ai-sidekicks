import type { SettingsControl } from "../types.js";
import { settingsControlAnchor } from "../control/anchor.js";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";

/** Rename in place, keeping the draft open on refusal until the person edits or cancels. */
export function Rename(props: {
  readonly control?: SettingsControl;
  readonly name: string;
  readonly label: string;
  readonly canSubmit?: (draft: string) => boolean;
  readonly rename: (name: string) => Promise<DaemonReply<unknown>>;
  readonly refusalDetail?: (refusal: ExtendedRefusal) => string;
  readonly onRenamed?: () => void;
}): ReactNode {
  const anchor = props.control ? settingsControlAnchor(props.control) : {};
  const [name, setName] = useState<string>();
  const { submit, pending, refusal, clear } = useRowEdit();
  const field = useRef<HTMLInputElement>(null);
  const editing = name !== undefined;
  useEffect(() => {
    if (editing) field.current?.select();
  }, [editing]);
  const cancel = (): void => {
    if (pending) return;
    clear();
    setName(undefined);
  };
  if (name === undefined) {
    return (
      <button
        {...anchor}
        type="button"
        className="meridian-clickable-word"
        onClick={() => setName(props.name)}
      >
        {props.control?.label ?? "Rename"}
      </button>
    );
  }
  return (
    <form
      {...anchor}
      className="meridian-settings-page__actions"
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.stopPropagation();
          event.preventDefault();
          cancel();
        }
      }}
      onSubmit={(event) => {
        event.preventDefault();
        submit(
          () => props.rename(name),
          () => {
            setName(undefined);
            props.onRenamed?.();
          },
        );
      }}
    >
      <input
        ref={field}
        className="meridian-form__input"
        aria-label={props.label}
        value={name}
        disabled={pending}
        aria-invalid={refusal !== undefined}
        onChange={(event) => {
          clear();
          setName(event.currentTarget.value);
        }}
      />
      <button type="button" className="meridian-clickable-word" disabled={pending} onClick={cancel}>
        Cancel
      </button>
      <button
        type="submit"
        className="meridian-clickable-word"
        disabled={pending || props.canSubmit?.(name) === false}
      >
        Rename
      </button>
      {refusal === undefined ? null : (
        <InlineRefusal
          code={refusal.code}
          detail={props.refusalDetail?.(refusal) ?? refusal.detail}
          attempt={refusal}
        />
      )}
    </form>
  );
}
