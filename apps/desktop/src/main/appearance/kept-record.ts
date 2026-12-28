// Main sets the platform scheme before any window exists and on each press. The shared
// appearance state keeps the file and the painted choices in step with the web client.

import type { NativeTheme } from "electron";

import { AppearanceState, type SchemeSaveFailure } from "#shared/appearance.js";
import { SYSTEM_SCHEME_PREFERENCE, type ColorScheme } from "#shared/color-scheme.js";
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

/** The write failure codes that mean the person may not write the file. */
const NO_PERMISSION_ERROR_CODES: readonly string[] = ["EACCES", "EPERM"];

/** Main's appearance record, the scheme in force, and the grounds a window is painted with. */
export class KeptAppearance extends AppearanceState {
  readonly #nativeTheme: KeptAppearanceOptions["nativeTheme"];
  readonly #host: KeptAppearanceOptions["host"];
  #hostScheme: ColorScheme | undefined;
  #isReadingHost = false;

  /** Reads the kept record and sets the platform scheme from it. */
  public constructor(options: KeptAppearanceOptions) {
    super(options.file.readSync(), {
      write: (record) => options.file.write(record),
      schemeFailure: schemeSaveFailureOf,
      applyScheme: () => this.#applyScheme(),
    });
    this.#nativeTheme = options.nativeTheme;
    this.#host = options.host;
    this.#applyScheme();
    this.#nativeTheme.on("updated", () => this.notify());
  }

  /** The scheme the platform draws in now: the one chosen, or the system's under `system`. */
  public get resolvedScheme(): ColorScheme {
    return this.#nativeTheme.shouldUseDarkColors ? "dark" : "light";
  }

  /** The ground a window's first frame is painted in, for the scheme in force now. */
  public get ground(): string {
    return this.record.grounds[this.resolvedScheme];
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

  #applyScheme(): void {
    this.#nativeTheme.themeSource =
      this.scheme === SYSTEM_SCHEME_PREFERENCE ? (this.#hostScheme ?? this.scheme) : this.scheme;
    this.refreshSystemScheme();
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
