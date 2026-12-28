import type { Place } from "@ai-sidekicks/contracts/place";
import type { ExtendedRefusal } from "./refusal/extensions.js";

/** A place is named only where a person has a choice of places. */
export function placeName(place: Place | undefined): string {
  if (place === undefined) return "";
  return place === "windows" ? "Windows" : `${place.distro} (WSL)`;
}

/** A distribution identifies a Linux path that may exist in multiple places. */
export function placedPath(path: string, place: Place | undefined): string {
  return typeof place === "object" ? `${place.distro} · ${path}` : path;
}

/** A missing or outdated distribution keeps the folder chooser open for another choice. */
export function distributionRefusal(refusal: ExtendedRefusal): string | undefined {
  const { code, distro } = refusal;
  if (distro === undefined) return undefined;
  switch (code) {
    case "repoMount.distributionNotFound":
    case "provider.distributionNotFound":
      return `No WSL distribution named ${distro} is on this computer.`;
    case "repoMount.distributionNeedsWsl2":
      return `${distro} runs on WSL 1. Convert it to WSL 2 or pick another folder.`;
    case "provider.distributionNeedsWsl2":
      return `${distro} needs WSL 2.`;
    default:
      return undefined;
  }
}
