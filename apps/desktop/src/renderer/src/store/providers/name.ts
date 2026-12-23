// A provider's name as a person reads it, which only the background service's provider list
// holds: the renderer keeps no table of provider names and never branches on a provider's id.

import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";

/** The name `providerId`'s section carries; throws as {@link providerSectionOf} does. */
export function providerNameOf(
  sections: readonly ProviderSection[],
  providerId: ProviderId,
): string {
  return providerSectionOf(sections, providerId).name;
}

/** Historical switches may name a provider whose driver is no longer installed. */
export function historicalProviderName(
  sections: readonly ProviderSection[],
  providerId: ProviderId,
): string {
  return sections.find((section) => section.provider === providerId)?.name ?? providerId;
}

/**
 * The installed provider's section. A missing section is an error for a live control.
 */
export function providerSectionOf(
  sections: readonly ProviderSection[],
  providerId: ProviderId,
): ProviderSection {
  const section = sections.find((held) => held.provider === providerId);
  if (section === undefined) {
    throw new Error(`The provider list holds no provider "${providerId}".`);
  }
  return section;
}
