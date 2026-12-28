// Where pressing a notification entry lands: an entry on its session or workflow run, and a provider's
// new build on that provider's section of Settings › Providers.

import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { attentionTarget } from "#shared/attention.js";
import { navigationRoute } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { SettingsPageId } from "#renderer/routing/settings-page-ids.js";

/** Open the resolved destination on the computer that raised the notification. */
export type OpenNotification = (place: AppRoute, machineId?: MachineId) => void;

/** The place one entry opens. Opening it resolves nothing; the daemon clears an entry. */
export function attentionEntryPlace(item: AttentionItem): AppRoute {
  if (item.trigger === "providerBuild") {
    return { kind: "settings", page: PROVIDERS_PAGE_ID, selection: item.providerBuild.provider };
  }
  return navigationRoute(attentionTarget(item));
}

/** The settings page a provider's section sits on. */
const PROVIDERS_PAGE_ID: SettingsPageId = "providers";
