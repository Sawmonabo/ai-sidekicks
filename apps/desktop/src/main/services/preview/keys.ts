import type { Input, InputEvent, WebContents } from "electron";
import { matchKeybindingPress } from "tinykeys";
import {
  carriesApplicationModifier,
  isFunctionKey,
  isModifierKey,
  pressForEvent,
  releasesChord,
  type KeyboardInputRules,
} from "#shared/chord.js";
import type { PreviewBindings, PreviewChord, PreviewPlacement } from "#shared/preview.js";

type Press = Omit<PreviewChord, keyof PreviewPlacement | "bindingsId" | "phase">;
type Action = PreviewBindings["keys"][number]["action"];
type KeyInput = Pick<Input, "key" | "code" | "control" | "meta" | "alt" | "shift"> &
  Partial<Pick<Input, "isComposing" | "isAutoRepeat">>;

interface ClaimedPress {
  readonly action: Exclude<Action, "inspect">;
  readonly press: Press & { readonly bindingsId: string };
}

/** The native side of a page's current bindings. Only main chooses the input rules. */
export class PageKeys {
  readonly #keyboard: KeyboardInputRules;
  readonly #listening = new WeakSet<WebContents>();
  #bindings: PreviewBindings | undefined;
  #held: Press | undefined;

  public constructor(keyboard: KeyboardInputRules) {
    this.#keyboard = keyboard;
  }

  public update(bindings: PreviewBindings | undefined): void {
    if (bindings?.id !== this.#bindings?.id) this.#held = undefined;
    this.#bindings = bindings;
  }

  public cancelHold(): void {
    this.#held = undefined;
  }

  /** A quick tap can end in this page before focus transfers to the console. */
  public release(input: Input): ClaimedPress["press"] | undefined {
    if (!this.#held || !this.#bindings || !isModifierKey(input.key)) return undefined;
    const up = describe(input);
    if (!releasesChord(this.#held, up)) return undefined;
    this.#held = undefined;
    return { ...up, bindingsId: this.#bindings.id };
  }

  public claim(input: Input): ClaimedPress | "inspect" | undefined {
    const bindings = this.#bindings;
    if (!bindings || input.isComposing) return undefined;
    const press = describe(input);
    const action = this.#match(press, input.modifiers);
    if (!action || action === "inspect") return action;
    // Plain and Shift-only keys always belong to the page, even with an invalid mirror.
    if (!carriesApplicationModifier(press)) return undefined;
    if (action === "hold" && !input.isAutoRepeat) this.#held = press;
    return { action, press: { ...press, bindingsId: bindings.id } };
  }

  public listenToTools(tools: WebContents, toggle: () => void): void {
    if (this.#listening.has(tools)) return;
    this.#listening.add(tools);
    // Docked developer tools deliver raw input without the page's before-input event.
    tools.on("input-event", (_event, input: InputEvent & Partial<Input>) => {
      if (input.type !== "rawKeyDown" || input.isAutoRepeat || input.isComposing) return;
      const { key, code, control, meta, alt, shift } = input;
      if (typeof key !== "string" || typeof code !== "string") return;
      if (control === undefined || meta === undefined || alt === undefined || shift === undefined)
        return;
      const press = describe({ key, code, control, meta, alt, shift });
      if (this.#match(press, input.modifiers) === "inspect") toggle();
    });
  }

  #match(press: Press, modifiers: readonly string[] | undefined): Action | undefined {
    const keys = this.#bindings?.keys;
    if (!keys?.length) return undefined;
    // Inspect can use F12 or another function key. Never take plain text or Shift alone.
    if (!carriesApplicationModifier(press) && !isFunctionKey(press.key)) return undefined;
    const flags: Readonly<Record<string, boolean>> = {
      Control: press.ctrlKey,
      Shift: press.shiftKey,
      Alt: press.altKey,
      Meta: press.metaKey,
      AltGraph: modifiers?.some((name) => /^altgr(?:aph)?$/i.test(name)) ?? false,
    };
    // Main has no DOM KeyboardEvent. tinykeys reads only the key, code and modifier state.
    const keyboard = Object.assign(new Event("keydown"), press, {
      getModifierState: (key: string) => flags[key] === true,
    });
    for (const binding of keys) {
      const candidate = pressForEvent(binding.press, keyboard, this.#keyboard);
      if (candidate && matchKeybindingPress(keyboard, candidate)) return binding.action;
    }
    return undefined;
  }
}

function describe(input: KeyInput): Press {
  return {
    key: input.key,
    code: input.code,
    ctrlKey: input.control,
    metaKey: input.meta,
    altKey: input.alt,
    shiftKey: input.shift,
    isComposing: input.isComposing ?? false,
    repeat: input.isAutoRepeat ?? false,
  };
}
