// The appearance record: the theme, the color scheme, the text size, the transcript width and the
// current theme's two grounds, the appearance painted from it with why its scheme was not saved,
// and the root element main stamps them on and the renderer keeps current. Main and the renderer
// both read these values, so they are declared here once.

import type { SettingsFileRepair } from "@ai-sidekicks/contracts/machine/settings";

import { formatPaintedHex } from "./color.js";
import {
  SYSTEM_SCHEME_PREFERENCE,
  type ColorScheme,
  type SchemePair,
  type SchemePreference,
} from "./color-scheme.js";
import { THEME_PALETTES, mapEveryTheme, type AppearanceTheme } from "./theme/registry.js";
import { tokenVariableName } from "./token-variable.js";

/**
 * The current theme's two grounds, as `#rrggbb` colors, the form the platform paints a window's
 * first frame in. Both are sent because under `system` main cannot know which one the first
 * frame after an operating-system change needs.
 */
export type AppearanceGrounds = Readonly<Record<ColorScheme, string>>;

/** The four text sizes, `Small · Default · Large · Larger`, as root font sizes in CSS pixels. */
export const TEXT_SIZES = [15, 16, 18, 20] as const;

/** One text size. */
export type TextSize = (typeof TEXT_SIZES)[number];

/**
 * The narrowest transcript width, in root font sizes: a tool row still fits its verb, its path
 * and its timing on one line.
 */
export const TRANSCRIPT_WIDTH_FLOOR = 35.5;

/** The widest transcript width, in root font sizes: prose still reads at the largest text size. */
export const TRANSCRIPT_WIDTH_CEILING = 74.5;

/** The appearance record main keeps in `appearance.json`: enums, numbers and colors. */
export interface AppearanceRecord {
  readonly theme: AppearanceTheme;
  readonly scheme: SchemePreference;
  /** The root font size, in CSS pixels. */
  readonly textSize: TextSize;
  /** The transcript column's width, in root-relative units. */
  readonly transcriptWidth: number;
  readonly grounds: AppearanceGrounds;
}

/**
 * Each theme's two grounds as the stylesheet paints them, in `#rrggbb`: the grounds a choice of
 * that theme hands main, which paints a window's first frame with them before any page loads.
 */
export const THEME_GROUNDS: Readonly<Record<AppearanceTheme, AppearanceGrounds>> = mapEveryTheme(
  (theme) => paintedGrounds(THEME_PALETTES[theme].colors.ground),
);

/**
 * The appearance a missing or broken record reads as: Meridian, following the system's scheme, at
 * the 16 px root, with the transcript at its reading measure of 57.5 root font sizes.
 */
export const DEFAULT_APPEARANCE_RECORD: AppearanceRecord = {
  theme: "meridian",
  scheme: SYSTEM_SCHEME_PREFERENCE,
  textSize: 16,
  transcriptWidth: 57.5,
  grounds: THEME_GROUNDS.meridian,
};

/**
 * The device could not save the active color scheme because permission was denied or no
 * clear cause was available.
 */
export type SchemeSaveFailure = "noPermission" | "unexplained";

/**
 * The record every window paints and why its scheme is unsaved. The failure is `null`
 * while the saved scheme is in force or no write has failed.
 */
export interface PaintedAppearance {
  readonly record: AppearanceRecord;
  readonly schemeSaveFailure: SchemeSaveFailure | null;
  /** What main put back when the appearance file was broken, until the next choice is written. */
  readonly repair?: SettingsFileRepair | undefined;
}

/** The part of the record a person chooses; the grounds come from the theme. */
export type AppearanceChoice = Pick<
  AppearanceRecord,
  "theme" | "scheme" | "textSize" | "transcriptWidth"
>;

/** Advance from the owner's active scheme even when a window has not heard the last press. */
export const CYCLE_SCHEME = "cycleScheme";

/** A choice changes specific fields or advances the active scheme by one step. */
export type AppearanceChange = Partial<AppearanceChoice> | typeof CYCLE_SCHEME;

const NEXT_SCHEME_PREFERENCE: Readonly<Record<SchemePreference, SchemePreference>> = {
  [SYSTEM_SCHEME_PREFERENCE]: "dark",
  dark: "light",
  light: SYSTEM_SCHEME_PREFERENCE,
};

interface AppearanceStorage {
  readonly write: (record: AppearanceRecord) => Promise<void>;
  /** When several writers share the record, hold exclusive access from read through save. */
  readonly withLatest?: (
    save: (current: AppearanceRecord) => Promise<AppearanceRecord>,
  ) => Promise<AppearanceRecord>;
  readonly applyScheme?: () => void;
  readonly schemeFailure?: (failure: unknown) => SchemeSaveFailure;
}

interface QueuedAppearance {
  change: Partial<AppearanceRecord>;
  readonly completion: PromiseWithResolvers<void>;
}

/**
 * A device paints a scheme at the press and all other choices only after saving them.
 * Changes during a write share one subsequent write, with the latest pick for each field.
 */
export class AppearanceState {
  readonly #storage: AppearanceStorage;
  readonly #listeners = new Set<() => void>();
  #painted: PaintedAppearance;
  #savedScheme: SchemePreference | undefined;
  #queued: QueuedAppearance | undefined;
  #isWriting = false;

  public constructor(
    initial: Pick<PaintedAppearance, "record" | "repair"> | undefined,
    storage: AppearanceStorage,
  ) {
    this.#storage = storage;
    // Defaults can be painted after a failed read but cannot stand in for a saved record.
    this.#savedScheme = initial?.record.scheme;
    this.#painted = {
      ...(initial ?? { record: DEFAULT_APPEARANCE_RECORD }),
      schemeSaveFailure: null,
    };
  }

  /** The record in force, excluding any temporary width preview. */
  public get record(): AppearanceRecord {
    return this.#painted.record;
  }

  /** The latest scheme picked, even if its write failed. */
  public get scheme(): SchemePreference {
    return this.record.scheme;
  }

  /** Stable until the applied record or its save status changes. */
  public get painted(): PaintedAppearance {
    return this.#painted;
  }

  /** Rejects when saving the edit fails. Only a theme change replaces its grounds. */
  public choose(change: AppearanceChange, grounds: AppearanceGrounds): Promise<void> {
    if (change === CYCLE_SCHEME) return this.chooseScheme(NEXT_SCHEME_PREFERENCE[this.scheme]);
    return this.#keep(change.theme === undefined ? change : { ...change, grounds });
  }

  /** The View menu changes only the scheme, preserving other pending edits. */
  public chooseScheme(scheme: SchemePreference): Promise<void> {
    return this.#keep({ scheme });
  }

  /** Listen for applied changes, including a change to the platform's scheme. */
  public subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  }

  /** A failed listener must not interrupt the write or other listeners. */
  protected notify(): void {
    for (const listener of this.#listeners) {
      try {
        listener();
      } catch (failure) {
        queueMicrotask(() => {
          throw failure;
        });
      }
    }
  }

  #keep(change: Partial<AppearanceRecord>): Promise<void> {
    const queued = (this.#queued ??= { change: {}, completion: Promise.withResolvers<void>() });
    queued.change = { ...queued.change, ...change };
    const { scheme } = change;
    if (scheme !== undefined && scheme !== this.scheme) {
      this.#painted = {
        ...this.#painted,
        record: { ...this.record, scheme },
        schemeSaveFailure: scheme === this.#savedScheme ? null : this.#painted.schemeSaveFailure,
      };
      this.#storage.applyScheme?.();
      this.notify();
    }
    if (!this.#isWriting) void this.#writeQueued();
    return queued.completion.promise;
  }

  async #writeQueued(): Promise<void> {
    this.#isWriting = true;
    for (let next = this.#queued; next !== undefined; next = this.#queued) {
      this.#queued = undefined;
      const { change } = next;
      // A later press while waiting for the lock belongs to the next write.
      const failedScheme = this.#painted.schemeSaveFailure ? this.scheme : undefined;
      let scheme = change.scheme;
      // If a shared read fails, a stale tab cannot vouch for its cached scheme.
      let previousScheme = this.#storage.withLatest ? undefined : this.#savedScheme;
      const save = async (latest?: AppearanceRecord): Promise<AppearanceRecord> => {
        if (latest) previousScheme = latest.scheme;
        // Retry a failed pick only while the scheme it would replace is still saved.
        if (!latest || latest.scheme === this.#savedScheme) scheme ??= failedScheme;
        const base = latest ?? this.record;
        const record = { ...base, ...change, scheme: scheme ?? base.scheme };
        await this.#storage.write(record);
        return record;
      };
      let saved: AppearanceRecord;
      try {
        saved = await (this.#storage.withLatest?.(save) ?? save());
      } catch (failure) {
        if (scheme !== undefined) {
          this.#savedScheme = previousScheme;
          this.#reportSchemeFailure(scheme, failure);
        } else if (previousScheme !== undefined) {
          // A failed unrelated edit cannot make another tab's pick a basis for retrying ours.
          this.#savedScheme = failedScheme === undefined ? previousScheme : undefined;
        }
        next.completion.reject(failure);
        continue;
      }
      this.#accept(saved);
      next.completion.resolve();
      this.notify();
    }
    this.#isWriting = false;
  }

  #reportSchemeFailure(scheme: SchemePreference, failure: unknown): void {
    // A later press owns its own outcome, even if it picked the same scheme again.
    if (this.#queued?.change.scheme !== undefined) return;
    const schemeSaveFailure =
      scheme === this.#savedScheme
        ? null
        : (this.#storage.schemeFailure?.(failure) ?? "unexplained");
    if (schemeSaveFailure === this.#painted.schemeSaveFailure) return;
    this.#painted = { ...this.#painted, schemeSaveFailure };
    this.notify();
  }

  #accept(saved: AppearanceRecord): void {
    // A successful write replaces any repair. A newer scheme stays in force.
    this.#savedScheme = saved.scheme;
    const scheme = this.#queued?.change.scheme ?? saved.scheme;
    this.#painted = { record: { ...saved, scheme }, schemeSaveFailure: null };
  }
}

/**
 * The root-element attribute an explicit scheme choice is stamped on. Absent under `system`, so
 * the stylesheet's `prefers-color-scheme` layer keeps deciding.
 */
export const SCHEME_ATTRIBUTE = "data-color-scheme";

/**
 * The root-element attribute carrying the scheme the page is drawn in, `light` or `dark`, under
 * `system` too, so code that reads the scheme, rather than styling by it, needs no media query.
 */
export const RESOLVED_SCHEME_ATTRIBUTE = "data-resolved-color-scheme";

/** The root-element attribute carrying the theme. */
export const THEME_ATTRIBUTE = "data-theme";

/** The root custom property every session's transcript reads its column width from. */
const TRANSCRIPT_WIDTH_PROPERTY = tokenVariableName("transcript-width");

/**
 * What the document's root element carries for one record: its attributes, one left off where
 * it is `undefined`, and its inline style properties. Main stamps it on the console document it
 * serves and the renderer applies it on every change, so the two write the same root.
 */
export interface RootAppearance {
  readonly attributes: Readonly<Record<string, string | undefined>>;
  readonly styleProperties: Readonly<Record<string, string>>;
}

/**
 * The root for `record`: the theme, the explicit scheme (none under `system`, so the
 * stylesheet's `prefers-color-scheme` layer keeps deciding), the scheme resolved to light or dark,
 * `platformScheme` under `system`, the root font size and the transcript width.
 */
export function composeRootAppearance(
  record: AppearanceRecord,
  platformScheme: ColorScheme,
): RootAppearance {
  const isSystem = record.scheme === SYSTEM_SCHEME_PREFERENCE;
  return {
    attributes: {
      [THEME_ATTRIBUTE]: record.theme,
      [SCHEME_ATTRIBUTE]: isSystem ? undefined : record.scheme,
      [RESOLVED_SCHEME_ATTRIBUTE]: isSystem ? platformScheme : record.scheme,
    },
    styleProperties: {
      "font-size": `${String(record.textSize)}px`,
      [TRANSCRIPT_WIDTH_PROPERTY]: `${String(record.transcriptWidth)}rem`,
    },
  };
}

function paintedGrounds(grounds: SchemePair): AppearanceGrounds {
  return {
    light: formatPaintedHex(grounds.light),
    dark: formatPaintedHex(grounds.dark),
  };
}
