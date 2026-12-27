import {
  createContext,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useSyncExternalStore,
} from "react";

/** One value a composer control currently offers. */
export interface ControlChoice {
  readonly name: string;
  readonly aliases?: readonly string[];
  readonly description?: string;
  readonly choose: () => void | Promise<boolean>;
}

/** An explicit-only shortcut runs when typed but stays out of suggestions. */
export interface ControlShortcut extends ControlChoice {
  readonly unlisted?: boolean;
}

/** A control exposes only the values and actions its current rendering accepts. */
export interface ComposerControl {
  /** The palette and bare commands can open this chooser without choosing a value. */
  readonly open?: (() => void) | undefined;
  readonly description?: string;
  readonly choices?: () => readonly ControlChoice[];
  /** Standalone words offered by this control, including any explicit-only requests. */
  readonly shortcuts?: readonly ControlShortcut[];
  readonly empty?: string;
  readonly press?: (argument: string) => boolean | Promise<boolean>;
  /** Providers can accept new effort levels before they appear in their catalog. */
  readonly unlisted?: (argument: string) => void | Promise<boolean>;
  readonly unavailable?: string;
}

/** Scoped to one composing line, including when that line precedes its session. */
export class ComposerControls {
  readonly #bindings = new Map<string, ComposerControl>();
  readonly #listeners = new Set<() => void>();
  #revision = 0;
  #completing: string | undefined;
  #dismissCompletion: (() => void) | undefined;

  /** Which control is currently offering values. */
  public completing = (): string | undefined => this.#completing;

  /** Subscribe only the open list to chip changes. */
  public subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  };

  /** The latest set of rendered values. */
  public revision = (): number => this.#revision;

  /** Only the open list on this line receives a card arrival. */
  public onCardOpen(dismiss: () => void): () => void {
    this.#dismissCompletion = dismiss;
    return () => {
      if (this.#dismissCompletion === dismiss) this.#dismissCompletion = undefined;
    };
  }

  /** The card leaves both the caret and the line's text alone. */
  public cardOpened(): void {
    this.#dismissCompletion?.();
  }

  /** Open a control’s data source only while the person completes that word. */
  public complete(name: string): () => void {
    this.#completing = name;
    this.#publish();
    return () => {
      this.#completing = undefined;
      this.#publish();
    };
  }

  /** Install the actions the current chips will accept. */
  public bind(controls: Readonly<Record<string, ComposerControl>>): () => void {
    for (const [name, binding] of Object.entries(controls)) this.#bindings.set(name, binding);
    this.#publish();
    return () => {
      for (const [name, binding] of Object.entries(controls)) {
        if (this.#bindings.get(name) === binding) this.#bindings.delete(name);
      }
      this.#publish();
    };
  }

  /** Find a mounted control without requiring a second catalog read. */
  public read(name: string): ComposerControl | undefined {
    return this.#bindings.get(name);
  }

  /** Exact matching only. A prefix can complete a value but cannot apply it. */
  public apply(name: string, argument: string): boolean | Promise<boolean> {
    const control = this.read(name);
    const pressed = control?.press?.(argument);
    if (pressed !== undefined && pressed !== false) return pressed;
    if (argument === "") {
      if (!control?.open || control.press) return false;
      control.open();
      return true;
    }
    const wanted = argument.toLowerCase();
    const choice = control
      ?.choices?.()
      .find((row) =>
        [row.name, ...(row.aliases ?? [])].some((value) => value.toLowerCase() === wanted),
      );
    if (choice !== undefined) return choice.choose() ?? true;
    if (control?.unlisted && !/\s/u.test(argument)) return control.unlisted(argument) ?? true;
    return false;
  }

  #publish(): void {
    this.#revision += 1;
    for (const listener of this.#listeners) listener();
  }
}

/** Lead menus use the same names on the chips and in the command palette. */
export const LEAD_CONTROL_NAMES = {
  model: "Model",
  effort: "Effort",
  fast: "Speed",
  plan: "Mode",
  level: "Permission level",
} as const;

/** The enclosing composer's currently mounted actions. */
export const ComposerControlsContext: React.Context<ComposerControls | undefined> = createContext<
  ComposerControls | undefined
>(undefined);

/** Register this render's chip actions for the lifetime of the chip. */
export function useBindComposerControls(controls: Readonly<Record<string, ComposerControl>>): void {
  const target = useContext(ComposerControlsContext);
  useLayoutEffect(() => target?.bind(controls), [target, controls]);
}

/** The composer owns the registry for as long as this draft is mounted. */
export function useComposerControls(): ComposerControls {
  return useMemo(() => new ComposerControls(), []);
}

/** A new card closes this line's list once. The person can keep typing while it waits. */
export function useDismissCompletionOnCard(...cards: readonly (string | undefined)[]): void {
  const controls = useContext(ComposerControlsContext);
  const previous = useRef(new Set<string | undefined>());
  useEffect(() => {
    const arrived = cards.some((id) => id !== undefined && !previous.current.has(id));
    previous.current = new Set(cards);
    if (arrived) controls?.cardOpened();
  });
}

/** Follow this line's choices only while it can display arguments. */
export function useControlChoices(name: string | undefined): ComposerControl | undefined {
  const controls = useContext(ComposerControlsContext);
  const active = name === undefined ? undefined : controls;
  useLayoutEffect(() => (name === undefined ? undefined : active?.complete(name)), [active, name]);
  useSyncExternalStore(active?.subscribe ?? ignoreChanges, active?.revision ?? emptyRevision);
  return name === undefined ? undefined : controls?.read(name);
}

/** Activate the same read that opening the control would start. */
export function useIsCompleting(name: string): boolean {
  const controls = useContext(ComposerControlsContext);
  return (
    useSyncExternalStore(
      controls?.subscribe ?? ignoreChanges,
      controls?.completing ?? emptyControl,
    ) === name
  );
}

function emptyControl(): undefined {
  return undefined;
}
function ignoreChanges(): () => void {
  return () => undefined;
}
function emptyRevision(): number {
  return 0;
}
