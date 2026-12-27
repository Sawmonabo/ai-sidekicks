import type { PreviewDeviceInput } from "@ai-sidekicks/contracts/preview/methods";
import type { PageInput, PageSurface } from "./source.js";
import { modifiers } from "./pointer.js";

/** Physical keys stay on the picture. Only an explicit Type press focuses the IME field. */
export function followKeyboard(
  { canvas, field }: Pick<PageSurface, "canvas" | "field">,
  input: PageInput,
  claimed: (event: KeyboardEvent) => boolean,
  signal: AbortSignal,
): void {
  const pressed = new Map<string, Extract<PreviewDeviceInput, { kind: "key" }>>();
  const release = (): void => {
    for (const key of pressed.values()) input.send(key);
    pressed.clear();
    field.value = "";
  };
  const sendText = (text: string): void => {
    if (!text) return;
    const key = { kind: "key", key: "Unidentified", code: "", modifiers: 0 } as const;
    input.send({ ...key, type: "down", text });
    input.send({ ...key, type: "up" });
  };
  const keyDown = (event: KeyboardEvent): void => {
    if (
      event.defaultPrevented ||
      event.isComposing ||
      !event.key ||
      event.key === "Process" ||
      event.key === "Unidentified"
    )
      return;
    const shortcut = (event.ctrlKey || event.metaKey) && !event.altKey;
    if (shortcut && event.key.toLowerCase() === "v") {
      event.preventDefault();
      event.stopPropagation();
      if (!event.repeat) input.paste();
      return;
    }
    if (claimed(event)) return;
    if (event.target === field && !shortcut && !event.altKey && [...event.key].length === 1) return;
    event.preventDefault();
    event.stopPropagation();
    const key = {
      kind: "key",
      key: event.key,
      code: event.code,
      modifiers: modifiers(event),
    } as const;
    const text =
      !shortcut &&
      (!event.altKey || event.getModifierState("AltGraph")) &&
      [...event.key].length === 1
        ? event.key
        : undefined;
    pressed.set(event.code || event.key, { ...key, type: "up" });
    input.send({ ...key, type: "down", ...(text ? { text } : {}) });
  };
  const keyUp = (event: KeyboardEvent): void => {
    const id = event.code || event.key;
    const key = pressed.get(id);
    if (!key) return;
    pressed.delete(id);
    event.preventDefault();
    event.stopPropagation();
    input.send({ ...key, modifiers: modifiers(event) });
  };
  for (const target of [canvas, field] as HTMLElement[]) {
    target.addEventListener("keydown", keyDown, { signal });
    target.addEventListener("keyup", keyUp, { signal });
    target.addEventListener("blur", release, { signal });
  }
  field.addEventListener(
    "beforeinput",
    (event) => {
      if (event.inputType === "deleteContentBackward" || event.inputType === "insertLineBreak") {
        event.preventDefault();
        const key = event.inputType === "insertLineBreak" ? "Enter" : "Backspace";
        input.send({ kind: "key", type: "down", key, code: key, modifiers: 0 });
        input.send({ kind: "key", type: "up", key, code: key, modifiers: 0 });
      }
    },
    { signal },
  );
  field.addEventListener(
    "input",
    (event) => {
      if ("isComposing" in event && event.isComposing) return;
      sendText(field.value);
      field.value = "";
    },
    { signal },
  );
  field.addEventListener(
    "compositionend",
    () => {
      sendText(field.value);
      field.value = "";
    },
    { signal },
  );
  signal.addEventListener(
    "abort",
    () => {
      field.value = "";
    },
    { once: true },
  );
}
