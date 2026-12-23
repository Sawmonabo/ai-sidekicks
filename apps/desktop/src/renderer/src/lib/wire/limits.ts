import { MICROS_PER_DOLLAR } from "./figures.js";

/** The bounds a session can inherit or replace for itself. */
export type SessionLimitKind = "steps" | "spend" | "tokens";

/** Per-provider limits share the same whole-number input as session limits. */
export type SettingsLimitKind = SessionLimitKind | "parallel" | "depth";

/** A blank clears the limit. An invalid amount has no wire value. */
export function readSessionLimit(
  kind: SettingsLimitKind,
  input: string,
): number | null | undefined {
  const text = input.trim();
  if (!text) return null;
  if (kind === "spend") {
    if (!/^(?:\d+(?:\.\d{0,6})?|\.\d{1,6})$/u.test(text)) return undefined;
    const [whole, fraction = ""] = text.split(".");
    // Parse the integer micros directly so rounding a large dollar amount cannot change a limit.
    const micros = Number((whole ?? "") + fraction.padEnd(6, "0"));
    return Number.isSafeInteger(micros) ? micros : undefined;
  }
  const count = Number(text);
  return /^\d+$/u.test(text) &&
    Number.isSafeInteger(count) &&
    count >= (kind === "parallel" ? 0 : 1)
    ? count
    : undefined;
}

/** Unrounded input text, including every cent and fractional cent of a spending limit. */
export function limitInput(kind: SettingsLimitKind, value: number | null): string {
  if (value === null) return "";
  if (kind !== "spend") return String(value);
  const digits = String(MICROS_PER_DOLLAR).length - 1;
  const raw = String(value).padStart(digits + 1, "0");
  const fraction = raw.slice(-digits).replace(/0+$/u, "");
  return raw.slice(0, -digits) + (fraction ? "." + fraction : "");
}

/** The input requirement for a limit the service cannot accept. */
export function limitRequirement(kind: SettingsLimitKind): string {
  switch (kind) {
    case "steps":
      return "1 or more, or empty for unlimited";
    case "parallel":
      return "Enter a whole number of zero or more";
    case "depth":
    case "tokens":
      return "Enter a whole number of 1 or more";
    case "spend":
      return "Enter a dollar amount of zero or more with up to six decimal places";
  }
}
