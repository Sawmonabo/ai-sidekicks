// Main's live copy of the appearance record and the platform appearance it drives. Made before
// `ready`, so the kept scheme reaches `nativeTheme.themeSource` before any window exists and the
// first frame resolves the right ground. Every change, from the renderer or from the View menu,
// goes through here. A color scheme is in force at the press: it sets the platform scheme and tells
// the listeners (the menu's tick, the windows' grounds, the renderer's subscription) before its
// write settles. A scheme whose write fails stays in force until the next launch, the file keeps
// the scheme it held, and why it failed is held, pushed with what is painted, until a later write
// succeeds or the saved scheme is picked again. The theme, the text size and the transcript width are in force only once written. One
// write runs at a time, so a later choice is never overwritten on disk by an earlier one finishing
// last, and the choices made while it runs are written as their last alone: a slider dragged
// through forty positions writes its first and its last, not forty files. Each write carries the
// scheme in force when its turn comes, and a View-menu pick is written over whatever is kept then,
// so a choice whose write failed never rides in on it. A listener that throws stops neither the
// others nor the writes.

import type { NativeTheme } from "electron";

import type { SettingsFileRepair } from "@ai-sidekicks/contracts/machine/settings";

import type {
  AppearanceChoice,
  AppearanceGrounds,
  AppearanceRecord,
  PaintedAppearance,
  SchemeSaveFailure,
} from "#shared/appearance.js";
import {
  SYSTEM_SCHEME_PREFERENCE,
  type ColorScheme,
  type SchemePreference,
} from "#shared/color-scheme.js";
import { describeFailure } from "#shared/failure-message.js";

import type { MainOperatingSystem } from "../operating-system/contract.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import type { AppearanceRecordFile } from "./record-file.js";

/** What the kept appearance is built over. */
export interface KeptAppearanceOptions {
  readonly file: Pick<AppearanceRecordFile, "readSync" | "write">;
  readonly nativeTheme: Pick<NativeTheme, "themeSource" | "shouldUseDarkColors" | "on">;
  readonly host?: {
    readonly read: NonNullable<MainOperatingSystem["readHostColorScheme"]>;
    readonly log: Pick<MainDiagnosticLog, "write">;
  };
}

/** A caller waiting on a choice's write: its own, or that of a later choice that replaced it. */
interface PendingChoice {
  readonly resolve: () => void;
  readonly reject: (failure: unknown) => void;
}

/**
 * What is written next, and every caller its write settles: the renderer's latest whole record, if
 * one waits, else the record kept, either with the scheme in force when its turn comes.
 */
interface QueuedRecord {
  readonly record: AppearanceRecord | undefined;
  readonly waiting: readonly PendingChoice[];
}

/** The write failure codes that mean the person may not write the file. */
const NO_PERMISSION_ERROR_CODES: readonly string[] = ["EACCES", "EPERM"];

/** Main's appearance record, the scheme in force, and the grounds a window is painted with. */
export class KeptAppearance {
  readonly #file: KeptAppearanceOptions["file"];
  readonly #nativeTheme: KeptAppearanceOptions["nativeTheme"];
  readonly #host: KeptAppearanceOptions["host"];
  #hostScheme: ColorScheme | undefined;
  #isReadingHost = false;
  readonly #listeners = new Set<() => void>();
  /** The record in force: the scheme as last picked, every other member as last written. */
  #record: AppearanceRecord;
  /** The scheme the file holds, which the next launch reads. */
  #savedScheme: SchemePreference;
  /**
   * Why the scheme in force could not be saved: held only while that scheme is not the saved one,
   * and dropped by a later write that succeeds or a pick of the saved scheme.
   */
  #heldFailure: SchemeSaveFailure | null = null;
  /** What the listeners and the windows were last given; a new object only when it changes. */
  #painted: PaintedAppearance;
  /** The repair the start's read made, kept until the next choice is written. */
  #repair: SettingsFileRepair | undefined;
  /** Whether a write runs now. */
  #isWriting = false;
  #queued: QueuedRecord | undefined;

  /** Reads the kept record and sets the platform scheme from it. */
  public constructor(options: KeptAppearanceOptions) {
    this.#file = options.file;
    this.#nativeTheme = options.nativeTheme;
    this.#host = options.host;
    const reading = this.#file.readSync();
    this.#record = reading.record;
    this.#repair = reading.repair;
    this.#savedScheme = this.#record.scheme;
    this.#painted = this.#snapshot();
    this.#applyScheme();
    // The operating system's own scheme moving changes which ground `system` paints.
    this.#nativeTheme.on("updated", () => {
      this.#notify();
    });
  }

  /**
   * The record in force, which every window paints and a served document is stamped with: the
   * default appearance until a choice is made.
   */
  public get record(): AppearanceRecord {
    return this.#record;
  }

  /** The scheme in force. */
  public get scheme(): SchemePreference {
    return this.#record.scheme;
  }

  /** The record in force and why its scheme is not saved: a new object only when either changes. */
  public get painted(): PaintedAppearance {
    return this.#painted;
  }

  /** The scheme the platform draws in now: the one chosen, or the system's under `system`. */
  public get resolvedScheme(): ColorScheme {
    return this.#nativeTheme.shouldUseDarkColors ? "dark" : "light";
  }

  /** The ground a window's first frame is painted in, for the scheme in force now. */
  public get ground(): string {
    return this.#record.grounds[this.resolvedScheme];
  }

  /** Recheck the host on focus or wake without changing the person's saved preference. */
  public refreshSystemScheme(): void {
    const host = this.#host;
    if (!host || this.scheme !== SYSTEM_SCHEME_PREFERENCE || this.#isReadingHost) return;
    this.#isReadingHost = true;
    void host.read().then(
      (scheme) => {
        this.#isReadingHost = false;
        this.#hostScheme = scheme;
        // A choice made while the host answered takes precedence.
        if (this.scheme === SYSTEM_SCHEME_PREFERENCE) {
          const source = scheme ?? SYSTEM_SCHEME_PREFERENCE;
          if (this.#nativeTheme.themeSource !== source) this.#nativeTheme.themeSource = source;
        }
      },
      (failure: unknown) => {
        this.#isReadingHost = false;
        host.log.write({
          level: "warning",
          source: "main/appearance",
          message: `Could not read the host's app color scheme: ${describeFailure(failure)}`,
        });
      },
    );
  }

  /**
   * The renderer's choice and its theme's grounds: a scheme other than the one in force is in force
   * at once, the rest once written. Rejects with the file's write failure; the other members stay
   * as they were, and the scheme stays in force.
   */
  public choose(choice: AppearanceChoice, grounds: AppearanceGrounds): Promise<void> {
    this.#press(choice.scheme);
    return this.#keep({ ...choice, grounds });
  }

  /**
   * The View menu's scheme pick, in force at once, written over the choice waiting to be written or
   * else the kept record. Rejects with the file's write failure, and the pick stays in force.
   */
  public chooseScheme(scheme: SchemePreference): Promise<void> {
    this.#press(scheme);
    return this.#keep(this.#queued?.record);
  }

  /** Calls `listener` after every change to what is painted or to the platform's scheme. */
  public subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  }

  /** Puts `scheme` in force now, before any write of it settles. */
  #press(scheme: SchemePreference): void {
    if (scheme === this.#record.scheme) {
      return;
    }
    this.#record = { ...this.#record, scheme };
    // Back on the saved scheme, nothing is left unsaved.
    if (scheme === this.#savedScheme) {
      this.#heldFailure = null;
    }
    this.#applyScheme();
    this.#publish();
  }

  #applyScheme(): void {
    this.#nativeTheme.themeSource =
      this.scheme === SYSTEM_SCHEME_PREFERENCE ? (this.#hostScheme ?? this.scheme) : this.scheme;
    this.refreshSystemScheme();
  }

  #keep(record: AppearanceRecord | undefined): Promise<void> {
    return new Promise((resolve, reject) => {
      // Replaces a choice still waiting, whose caller now settles with this one.
      this.#queued = {
        record,
        waiting: [...(this.#queued?.waiting ?? []), { resolve, reject }],
      };
      if (!this.#isWriting) {
        void this.#writeQueued();
      }
    });
  }

  async #writeQueued(): Promise<void> {
    this.#isWriting = true;
    for (let next = this.#queued; next !== undefined; next = this.#queued) {
      this.#queued = undefined;
      // Built now, over the record kept once the write before it settled.
      const record = { ...(next.record ?? this.#record), scheme: this.#record.scheme };
      const carriesScheme = record.scheme !== this.#savedScheme;
      try {
        await this.#file.write(record);
      } catch (failure) {
        // Held only while a scheme other than the saved one is in force: a pick of the saved one
        // since then left nothing unsaved.
        if (carriesScheme && this.#record.scheme !== this.#savedScheme) {
          this.#heldFailure = schemeSaveFailureOf(failure);
          this.#publish();
        }
        for (const choice of next.waiting) {
          choice.reject(failure);
        }
        continue;
      }
      this.#savedScheme = record.scheme;
      this.#heldFailure = null;
      // The write replaced the repaired file.
      this.#repair = undefined;
      // A scheme picked while this record was written stays in force.
      this.#record = { ...record, scheme: this.#record.scheme };
      for (const choice of next.waiting) {
        choice.resolve();
      }
      this.#publish();
    }
    this.#isWriting = false;
  }

  /** What is painted rebuilt where it changed, then told to the listeners. */
  #publish(): void {
    if (
      this.#painted.record !== this.#record ||
      this.#painted.schemeSaveFailure !== this.#heldFailure ||
      this.#painted.repair !== this.#repair
    ) {
      this.#painted = this.#snapshot();
    }
    this.#notify();
  }

  #snapshot(): PaintedAppearance {
    return {
      record: this.#record,
      schemeSaveFailure: this.#heldFailure,
      ...(this.#repair === undefined ? {} : { repair: this.#repair }),
    };
  }

  #notify(): void {
    for (const listener of this.#listeners) {
      try {
        listener();
      } catch (failure) {
        // Thrown again on its own task, where main's uncaught-error handling reports it, so the
        // other listeners still hear the change and the choice stays kept.
        queueMicrotask(() => {
          throw failure;
        });
      }
    }
  }
}

/** Why a write failed, read from its error code: only a refused permission has plain words. */
function schemeSaveFailureOf(failure: unknown): SchemeSaveFailure {
  if (typeof failure !== "object" || failure === null) {
    return "unexplained";
  }
  if ("code" in failure) {
    const { code } = failure;
    return typeof code === "string" && NO_PERMISSION_ERROR_CODES.includes(code)
      ? "noPermission"
      : "unexplained";
  }
  // A write whose temporary file could not be removed either carries the write's own failure.
  return "cause" in failure ? schemeSaveFailureOf(failure.cause) : "unexplained";
}
