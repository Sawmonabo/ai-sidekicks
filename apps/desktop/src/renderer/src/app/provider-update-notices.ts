import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { ProviderInstallUpdateProgress } from "@ai-sidekicks/contracts/provider/install";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import type { Unsubscribe } from "#shared/preload-api.js";
import { attentionEntryPlace } from "#renderer/layout/NotificationsList/entry-place.js";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import { providerUpdates, type Progress } from "#renderer/services/daemon/installation.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AttentionReading } from "#renderer/store/attention/summary.js";
import { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { ProviderSectionsState } from "#renderer/store/providers/sections.js";
import type { AppToastSource } from "#renderer/store/window/toasts.js";
import type { WindowStores } from "./window/stores.js";

const MAX_RECEIPTS = 512;

/** One notice for the lifetime of a release, through a manual press or an external upgrade. */
export class ProviderUpdateNotices {
  readonly #bridge: PlatformBridge;
  readonly #windows: WindowStores;
  readonly #receipts: DurableViewState<Receipts>;
  readonly #live = new Map<string, Notice>();
  #reading: AttentionReading = { phase: "reading" };
  #providers: ProviderSectionsState = { status: "reading" };
  #ready = false;
  #closed = false;

  public constructor(bridge: PlatformBridge, windows: WindowStores, store: UiStateStore) {
    this.#bridge = bridge;
    this.#windows = windows;
    this.#receipts = new DurableViewState<Receipts>({
      store,
      key: "displayed-provider-updates",
      valueClass: "preference",
      initial: {},
      narrow: receipts,
    });
  }

  public open(): void {
    this.#closed = false;
    void this.#receipts.hydrate().then(() => {
      if (this.#closed) return;
      this.#ready = true;
      this.sync(this.#reading, this.#providers);
    });
  }

  public close(): void {
    this.#closed = true;
    for (const notice of this.#live.values()) this.#withdraw(notice);
    this.#receipts.dispose();
  }

  public sync(reading: AttentionReading, providers: ProviderSectionsState): void {
    this.#reading = reading;
    this.#providers = providers;
    if (!this.#ready) return;
    if (reading.phase !== "read") {
      for (const notice of this.#live.values()) this.#present(notice);
      return;
    }
    const entries = reading.summary.earlier.filter(
      (item): item is Entry => item.trigger === "providerBuild",
    );
    const current = new Set(entries.map((entry) => entry.id));
    for (const notice of this.#live.values()) {
      if (!current.has(notice.entry.id)) this.#withdraw(notice);
    }
    for (const entry of entries) this.#syncEntry(entry);
  }

  #syncEntry(entry: Entry): void {
    let notice = this.#live.get(entry.id);
    if (
      !notice ||
      notice.entry.createdAt !== entry.createdAt ||
      notice.entry.stateWord !== entry.stateWord
    ) {
      notice?.stop?.();
      const created: Notice = {
        entry,
        source: `provider-update:${entry.id}`,
        settings: () => this.#windows.commandWindow()?.store.navigate(attentionEntryPlace(entry)),
        update: () => void this.#start(created),
        request: undefined,
        stop: undefined,
        reading: {},
        starting: false,
        refused: false,
        shown: false,
        attempt: 0,
      };
      notice = created;
      this.#live.set(entry.id, created);
    }
    if (entry.providerBuild.fromVersion === undefined) {
      const request = activeCommand(entry, this.#providers);
      if (
        notice.stop &&
        (!request || (request.place === "windows") !== (notice.request?.place === "windows"))
      ) {
        notice.stop();
        notice.stop = undefined;
        notice.request = undefined;
        if (notice.starting || notice.reading.frame?.state === "running") {
          notice.starting = false;
          notice.reading = { isInterrupted: true };
        }
      }
      if (request && !notice.stop) this.#watch(notice, request);
    }
    this.#present(notice);
  }

  #watch(notice: Notice, request: ProviderPlaceRequest): void {
    notice.request = request;
    notice.stop = providerUpdates.watch(this.#bridge, request, (reading) => {
      if (this.#live.get(notice.entry.id) !== notice) return;
      if (reading.frame?.state === "running" && notice.reading.frame?.state !== "running")
        notice.attempt++;
      notice.reading = reading;
      notice.starting = false;
      notice.refused = false;
      this.#present(notice);
    });
  }

  async #start(notice: Notice): Promise<void> {
    const { request, entry } = notice;
    if (
      this.#live.get(entry.id) !== notice ||
      notice.starting ||
      notice.reading.frame?.state === "running"
    )
      return;
    if (
      !request ||
      !notice.reading.frame ||
      notice.reading.refusal ||
      this.#reading.phase !== "read" ||
      !this.#reading.isCurrent()
    ) {
      notice.settings();
      return;
    }
    notice.starting = true;
    this.#present(notice);
    const reply = await providerUpdates.start(this.#bridge, { ...request, offerId: entry.id });
    if (this.#live.get(entry.id) !== notice || !notice.starting || reply.status === "served")
      return;
    notice.starting = false;
    notice.refused = true;
    this.#present(notice);
  }

  #withdraw(notice: Notice): void {
    notice.stop?.();
    this.#windows.toasts.withdraw(notice.source);
    this.#live.delete(notice.entry.id);
  }

  #present(notice: Notice): void {
    const { entry, reading, source } = notice;
    const title = formatWireString(entry.displayName);
    const installed = entry.providerBuild.fromVersion !== undefined;
    if (
      !installed &&
      !notice.shown &&
      (!notice.request || (!reading.frame && !reading.refusal && !reading.isInterrupted))
    )
      return;
    // The verified installation change can reach the progress stream before
    // the matching bell entry. Do not briefly re-offer the completed job.
    const running =
      notice.starting ||
      reading.frame?.state === "running" ||
      (reading.frame?.state === "updated" &&
        reading.frame.toVersion === entry.providerBuild.toVersion) ||
      (reading.frame?.state === "current" && !reading.isReplay);
    const admin = reading.frame?.state === "needsAdministrator";
    const failed =
      notice.refused || reading.isInterrupted || reading.frame?.state === "notUpdated" || admin;
    const phase = installed ? "installed" : failed ? "failed" : "offer";
    const receipt = `${entry.id}:${phase}`;
    const prior = this.#receipts.value;
    if (
      !notice.shown &&
      !notice.attempt &&
      (prior[receipt] || (!installed && !failed && prior[`${entry.id}:failed`]))
    )
      return;
    notice.shown = true;
    const settings =
      !notice.request ||
      !reading.frame ||
      this.#reading.phase !== "read" ||
      reading.refusal ||
      admin ||
      notice.refused;
    let detail = entry.stateWord;
    if (failed && !running) {
      if (admin) detail = "This update needs an administrator.";
      else if (notice.refused) detail = "Couldn't start the update.";
      else if (
        reading.isInterrupted ||
        (reading.frame?.state === "notUpdated" && reading.frame.isUnconfirmed)
      ) {
        detail = "Couldn't confirm the update.";
      } else detail = "The update failed.";
    }
    this.#windows.toasts.publish({
      source,
      revision: `${running ? "running" : phase}:${String(notice.attempt)}`,
      title,
      detail: formatWireString(detail),
      ink: failed && !running ? "refused" : "settled",
      leaving: { kind: installed ? "fade" : "close" },
      act: installed
        ? undefined
        : {
            kind: "action",
            label: settings ? "Settings" : running ? "Updating…" : failed ? "Try again" : "Update",
            isBusy: running,
            onAct: settings ? notice.settings : notice.update,
          },
      onDisplayed: () => this.#remember(receipt),
    });
  }

  #remember(receipt: string): void {
    if (this.#receipts.value[receipt] || this.#receipts.lastRefusal) return;
    // Prune releases that have left the projection. Bound even a very large inventory.
    const kept = Object.keys(this.#receipts.value)
      .filter((key) => this.#live.has(key.slice(0, key.lastIndexOf(":"))))
      .slice(1 - MAX_RECEIPTS);
    void this.#receipts.commit(
      Object.fromEntries([...kept, receipt].map((key) => [key, true] as const)),
    );
  }
}

type Entry = Extract<AttentionItem, { trigger: "providerBuild" }>;
type Receipts = Readonly<Record<string, boolean>>;
type Reading = Progress<ProviderInstallUpdateProgress>;

interface Notice {
  readonly entry: Entry;
  readonly source: AppToastSource;
  readonly settings: () => void;
  readonly update: () => void;
  request: ProviderPlaceRequest | undefined;
  stop: Unsubscribe | undefined;
  reading: Reading;
  starting: boolean;
  refused: boolean;
  attempt: number;
  shown: boolean;
}

// Keep just opaque moment IDs and the phases displayed, never command paths or version text.
function receipts(value: unknown): Receipts | undefined {
  if (!isWireRecord(value)) return undefined;
  const kept: Record<string, boolean> = {};
  for (const [key, seen] of Object.entries(value)) {
    if (seen === true && /^providerBuild:[0-9a-f]{32}:(offer|failed|installed)$/u.test(key))
      kept[key] = true;
  }
  return kept;
}

function activeCommand(
  entry: Entry,
  state: ProviderSectionsState,
): ProviderPlaceRequest | undefined {
  if (state.status !== "served") return undefined;
  const { provider, place, toVersion } = entry.providerBuild;
  const distro = typeof place === "object" ? place.distro : undefined;
  if (distro && state.stoppedDistributions?.some((row) => row.distro === distro)) return undefined;
  const selected = state.sections
    .find((section) => section.provider === provider)
    ?.places.find(
      (row) => (typeof row.place === "object" ? row.place.distro : undefined) === distro,
    );
  const installed = selected?.installation;
  if (
    !selected ||
    installed?.state !== "installed" ||
    !installed.canUpdate ||
    installed.latestVersion !== toVersion
  )
    return undefined;
  return selected.place === undefined ? { provider } : { provider, place: selected.place };
}
