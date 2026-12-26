// The facts about this build and this machine that main hands every window at start. The
// machine's region and clock can change while the app runs; main pushes each change after.
//
// Main passes them as renderer switches through `webPreferences.additionalArguments`. The
// sandboxed preload cannot import Electron's `app`, so it reads the switches off its own
// `process.argv` and exposes them as the bridge's `app` namespace. Both spellings of each
// switch live here once.

import type { Arch, SupportedPlatform } from "@ai-sidekicks/contracts/platform";
import { supportedPlatform } from "@ai-sidekicks/contracts/platform/check";

import { readRequiredSwitchValue, readSwitchValue } from "./renderer-switch.js";

/** The processor architectures a build runs on. */
const SUPPORTED_ARCHES: readonly Arch[] = ["arm64", "x64"];

/** The two clocks a machine is set to, in `Intl`'s spelling: 12-hour and 24-hour. */
const HOUR_CYCLES = ["h12", "h23"] as const;

/** A machine's 12- or 24-hour clock, in `Intl`'s spelling. */
export type HourCycle = (typeof HOUR_CYCLES)[number];

/** The facts the bridge's `app` namespace carries, as they stood when the window started. */
export interface AppFacts {
  readonly version: string;
  readonly platform: SupportedPlatform;
  /** Names and disclosures for this desktop, independent of a project's execution place. */
  readonly hostWords: {
    readonly device: string;
    readonly reveal: string;
    readonly wslSignIn?: string;
  };
  /** The microphone privacy pane main offers to open. */
  readonly microphoneSettings?: string;
  /** Installation disclosure and remedies on hosts that schedule wakes through a helper. */
  readonly wakeHelper?: {
    readonly disclosure: string;
    readonly turnedOff?: string;
    readonly missing: string;
  };
  readonly arch: Arch;
  /**
   * Whether the system keeps a primary selection, the text a middle-click pastes, beside its
   * clipboard; the renderer reads this, never the platform, to write and honor one.
   */
  readonly hasPrimarySelection: boolean;
  /** The window compositor owns cross-window drags and the placement of new windows. */
  readonly usesNativeViewDrag?: true;
  /** Draw the window title beside the system's caption buttons. */
  readonly drawsWindowTitle?: true;
  /** The app's UI language, which carries no hour cycle and never decides a clock or a date. */
  readonly locale: string;
  /** The machine's physical memory in bytes; the screen's cache budgets are a share of it. */
  readonly physicalMemoryBytes: number;
  /** The canonical BCP 47 locale the machine writes dates in, from its region settings. */
  readonly regionLocale: string;
  /** The machine's 12- or 24-hour clock, which every clock figure is written in. */
  readonly hourCycle: HourCycle;
}

/** The machine's region and 12- or 24-hour clock, the two facts that change while the app runs. */
export type MachineClock = Pick<AppFacts, "regionLocale" | "hourCycle">;

const VERSION_SWITCH = "--sidekicks-app-version=";
const MICROPHONE_SWITCH = "--sidekicks-microphone-settings=";
const WAKE_HELPER_SWITCH = "--sidekicks-wake-helper=";
const WAKE_HELPER_OFF_SWITCH = "--sidekicks-wake-helper-off=";
const WAKE_HELPER_MISSING_SWITCH = "--sidekicks-wake-helper-missing=";
const PLATFORM_SWITCH = "--sidekicks-app-platform=";
const DEVICE_SWITCH = "--sidekicks-device-word=";
const REVEAL_SWITCH = "--sidekicks-reveal-action=";
const WSL_SIGN_IN_SWITCH = "--sidekicks-wsl-sign-in=";
const ARCH_SWITCH = "--sidekicks-app-arch=";
const WINDOW_TITLE_SWITCH = "--sidekicks-draw-window-title=";
const NATIVE_DRAG_SWITCH = "--sidekicks-native-view-drag=";
const PRIMARY_SELECTION_SWITCH = "--sidekicks-app-primary-selection=";
const LOCALE_SWITCH = "--sidekicks-app-locale=";
const PHYSICAL_MEMORY_SWITCH = "--sidekicks-app-physical-memory=";
const REGION_LOCALE_SWITCH = "--sidekicks-app-region-locale=";
const HOUR_CYCLE_SWITCH = "--sidekicks-app-hour-cycle=";

/** `arch` as a supported one; throws for any other. */
export function supportedArch(arch: string): Arch {
  const supported = SUPPORTED_ARCHES.find((candidate) => candidate === arch);
  if (supported === undefined) {
    throw new RangeError(`This build does not run on the ${arch} architecture.`);
  }
  return supported;
}

/** `hourCycle` as one of the two clocks; throws for any other. */
function supportedHourCycle(hourCycle: string): HourCycle {
  const supported = HOUR_CYCLES.find((candidate) => candidate === hourCycle);
  if (supported === undefined) {
    throw new RangeError(`${hourCycle} is not a 12- or 24-hour clock.`);
  }
  return supported;
}

/** A switch's `true` or `false` as a boolean; throws for any other value. */
function switchBoolean(value: string): boolean {
  if (value !== "true" && value !== "false") {
    throw new RangeError(`${value} is not true or false.`);
  }
  return value === "true";
}

/** `locale` as the canonical BCP 47 tag `Intl` spells it. Throws a `RangeError` for no tag. */
export function canonicalLocale(locale: string): string {
  const [canonical] = Intl.getCanonicalLocales(locale);
  if (canonical === undefined) {
    throw new RangeError(`${locale} is not a locale.`);
  }
  return canonical;
}

/** The renderer switches that carry the facts into a window; each value is URI-encoded. */
export function appFactsSwitches(facts: AppFacts): string[] {
  return [
    `${VERSION_SWITCH}${encodeURIComponent(facts.version)}`,
    `${PLATFORM_SWITCH}${facts.platform}`,
    `${DEVICE_SWITCH}${encodeURIComponent(facts.hostWords.device)}`,
    `${REVEAL_SWITCH}${encodeURIComponent(facts.hostWords.reveal)}`,
    ...(facts.hostWords.wslSignIn === undefined
      ? []
      : [`${WSL_SIGN_IN_SWITCH}${encodeURIComponent(facts.hostWords.wslSignIn)}`]),
    ...(facts.microphoneSettings === undefined
      ? []
      : [`${MICROPHONE_SWITCH}${encodeURIComponent(facts.microphoneSettings)}`]),
    ...(facts.wakeHelper === undefined
      ? []
      : [
          `${WAKE_HELPER_SWITCH}${encodeURIComponent(facts.wakeHelper.disclosure)}`,
          ...(facts.wakeHelper.turnedOff === undefined
            ? []
            : [`${WAKE_HELPER_OFF_SWITCH}${encodeURIComponent(facts.wakeHelper.turnedOff)}`]),
          `${WAKE_HELPER_MISSING_SWITCH}${encodeURIComponent(facts.wakeHelper.missing)}`,
        ]),
    `${ARCH_SWITCH}${facts.arch}`,
    ...(facts.drawsWindowTitle ? [`${WINDOW_TITLE_SWITCH}true`] : []),
    ...(facts.usesNativeViewDrag ? [`${NATIVE_DRAG_SWITCH}true`] : []),
    `${PRIMARY_SELECTION_SWITCH}${String(facts.hasPrimarySelection)}`,
    `${LOCALE_SWITCH}${encodeURIComponent(facts.locale)}`,
    `${PHYSICAL_MEMORY_SWITCH}${String(facts.physicalMemoryBytes)}`,
    `${REGION_LOCALE_SWITCH}${encodeURIComponent(facts.regionLocale)}`,
    `${HOUR_CYCLE_SWITCH}${facts.hourCycle}`,
  ];
}

/**
 * The facts a window's switches carry. Throws when one is missing or out of range: main always
 * passes all required facts, and a made-up value would be a fact nobody read.
 */
export function readAppFactsSwitches(argv: readonly string[]): AppFacts {
  const wslSignIn = readSwitchValue(argv, WSL_SIGN_IN_SWITCH);
  const microphoneSettings = readSwitchValue(argv, MICROPHONE_SWITCH);
  const disclosure = readSwitchValue(argv, WAKE_HELPER_SWITCH);
  const turnedOff = readSwitchValue(argv, WAKE_HELPER_OFF_SWITCH);
  const physicalMemoryBytes = Number(readRequiredSwitchValue(argv, PHYSICAL_MEMORY_SWITCH));
  if (!Number.isSafeInteger(physicalMemoryBytes) || physicalMemoryBytes <= 0) {
    throw new RangeError("The physical memory switch is not a positive whole number of bytes.");
  }
  return {
    version: readRequiredSwitchValue(argv, VERSION_SWITCH),
    ...(microphoneSettings === undefined ? {} : { microphoneSettings }),
    ...(disclosure === undefined
      ? {}
      : {
          wakeHelper: {
            disclosure,
            ...(turnedOff === undefined ? {} : { turnedOff }),
            missing: readRequiredSwitchValue(argv, WAKE_HELPER_MISSING_SWITCH),
          },
        }),
    platform: supportedPlatform(readRequiredSwitchValue(argv, PLATFORM_SWITCH)),
    hostWords: {
      device: readRequiredSwitchValue(argv, DEVICE_SWITCH),
      reveal: readRequiredSwitchValue(argv, REVEAL_SWITCH),
      ...(wslSignIn === undefined ? {} : { wslSignIn }),
    },
    arch: supportedArch(readRequiredSwitchValue(argv, ARCH_SWITCH)),
    ...(readSwitchValue(argv, WINDOW_TITLE_SWITCH) === "true" ? { drawsWindowTitle: true } : {}),
    ...(readSwitchValue(argv, NATIVE_DRAG_SWITCH) === "true" ? { usesNativeViewDrag: true } : {}),
    hasPrimarySelection: switchBoolean(readRequiredSwitchValue(argv, PRIMARY_SELECTION_SWITCH)),
    locale: readRequiredSwitchValue(argv, LOCALE_SWITCH),
    physicalMemoryBytes,
    regionLocale: canonicalLocale(readRequiredSwitchValue(argv, REGION_LOCALE_SWITCH)),
    hourCycle: supportedHourCycle(readRequiredSwitchValue(argv, HOUR_CYCLE_SWITCH)),
  };
}
