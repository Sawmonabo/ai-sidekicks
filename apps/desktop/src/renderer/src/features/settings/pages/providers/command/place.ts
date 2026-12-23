import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { Place } from "@ai-sidekicks/contracts/place";
import type {
  ProviderInstallation,
  ProviderPlaceReading,
  ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";

/** A place is named only where a person has a choice of places. */
export function placeName(place: Place | undefined): string {
  if (place === undefined) return "";
  return place === "windows" ? "Windows" : `${place.distro} (WSL)`;
}

/** Find the installation a switch belongs to by distribution, independently of row order. */
export function placeReading(
  section: ProviderSection,
  place: Place | undefined,
): ProviderPlaceReading | undefined {
  return section.places.find((reading) => placeName(reading.place) === placeName(place));
}

/** A command request can name a specific installation on Windows. */
export function commandControlId(provider: ProviderId, place: Place | undefined): string {
  return typeof place === "object" ? `${provider}:${placeName(place)}` : provider;
}

/** The service compares the parsed version when available. Keep the command’s output on hover. */
export function commandVersion(
  installation: Extract<ProviderInstallation, { state: "installed" }>,
): {
  readonly value: string;
  readonly hoverLabel: string | undefined;
} {
  const { parsedVersion, rawVersion } = installation;
  return {
    value: parsedVersion ?? rawVersion,
    hoverLabel:
      parsedVersion === rawVersion || parsedVersion === undefined ? undefined : rawVersion,
  };
}

/** An unchecked distribution keeps the provider from being declared absent. */
export function installationState({
  places,
}: ProviderSection): ProviderInstallation["state"] | "checking" | undefined {
  if (places.some(({ installation }) => installation?.state === "installed")) return "installed";
  if (places.some((place) => place.isChecking)) return "checking";
  if (places.some(({ installation }) => installation?.state === "indeterminate"))
    return "indeterminate";
  if (places.some(({ installation }) => installation === null)) return undefined;
  if (places.some(({ installation }) => installation?.state === "notInstalled"))
    return "notInstalled";
  return "noBuildForSystem";
}

/** The words for the command check on the provider, one place or a disabled setting. */
export function installationWords(state: ReturnType<typeof installationState>): string {
  switch (state) {
    case "checking":
      return "Checking…";
    case undefined:
      return "Not checked yet";
    case "installed":
      return "Installed";
    case "notInstalled":
      return "Not installed";
    case "indeterminate":
      return "Cannot tell right now";
    case "noBuildForSystem":
      return "No build for this system";
    case "distributionNeedsWsl2":
      return "Needs WSL 2";
  }
}
