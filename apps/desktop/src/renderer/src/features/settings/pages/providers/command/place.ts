import type { Place } from "@ai-sidekicks/contracts/place";
import type {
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
