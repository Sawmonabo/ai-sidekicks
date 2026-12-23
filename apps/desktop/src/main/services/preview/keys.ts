import type { Input, WebContents } from "electron";
import { matchKeybindingPress, parseKeybinding, type KeybindingPress } from "tinykeys";
import type { PreviewChord, PreviewPaneRect, PreviewPlacement } from "#shared/preview.js";

type Press = Omit<PreviewChord, keyof PreviewPlacement>;

function parse(chords: readonly string[]): KeybindingPress[] {
  return chords.flatMap((chord) => {
    const parts = parseKeybinding(chord);
    return parts.length === 1 ? parts : [];
  });
}

function matches(bindings: readonly KeybindingPress[], press: Press): boolean {
  if (bindings.length === 0) return false;
  const modifiers: Record<string, boolean> = {
    Control: press.ctrlKey,
    Shift: press.shiftKey,
    Alt: press.altKey,
    Meta: press.metaKey,
  };
  // tinykeys reads only the key, code and modifier state. Main has no DOM KeyboardEvent.
  const keyboard = Object.assign(new Event("keydown"), press, {
    getModifierState: (key: string) => modifiers[key] === true,
  });
  return bindings.some((binding) => matchKeybindingPress(keyboard, binding));
}

function describe(input: Input): Press {
  return {
    key: input.key,
    code: input.code,
    ctrlKey: input.control,
    metaKey: input.meta,
    altKey: input.alt,
    shiftKey: input.shift,
    isComposing: input.isComposing,
  };
}

/** The native side's mirror of the pane's live bindings. Ordinary typing stays in the page. */
export class PageKeys {
  #chords: KeybindingPress[] = [];
  #inspect: KeybindingPress[] = [];
  readonly #listening = new WeakSet<WebContents>();

  public update(bindings: NonNullable<PreviewPaneRect["bindings"]>): void {
    this.#chords = parse(bindings.chords);
    this.#inspect = parse(bindings.inspect);
  }

  public claim(input: Input): Press | "inspect" | undefined {
    const press = describe(input);
    if (matches(this.#inspect, press)) return "inspect";
    if (!(input.control || input.alt || input.meta)) return undefined;
    return matches(this.#chords, press) ? press : undefined;
  }

  public listenToTools(tools: WebContents, toggle: () => void): void {
    if (this.#listening.has(tools)) return;
    this.#listening.add(tools);
    tools.on("input-event", (_event, received) => {
      // Electron delivers Chromium's keyboard fields with the otherwise generic input event.
      const input = received as unknown as Input;
      if (
        input.type === "rawKeyDown" &&
        !input.isComposing &&
        !input.isAutoRepeat &&
        this.claim(input) === "inspect"
      )
        toggle();
    });
  }
}
