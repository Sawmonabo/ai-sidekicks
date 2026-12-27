// A projection is a complete snapshot. Keep only the OS handles of moments still standing and
// the decisions whose acknowledgement may be in flight when the service connection changes.

import { Notification } from "electron";
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type { NavigationRequest } from "#shared/preload-api.js";
import type {
  AttentionBannerSettledState,
  AttentionItem,
  AttentionProjection,
  BannerDelivery,
  DeviceBanner,
} from "@ai-sidekicks/contracts/attention";
import { attentionTarget } from "#shared/attention.js";
import { describeFailure } from "#shared/failure-message.js";
import type { MainOperatingSystem } from "../../operating-system/contract.js";
import type { MainDaemonClient } from "../daemon/client/process.js";

type BannerEntry = Exclude<AttentionItem, { trigger: "providerBuild" }>;

/** The parts of main a pending notification needs. */
export interface PosterOptions {
  readonly isAppVisible: () => boolean;
  readonly operatingSystem: Pick<MainOperatingSystem, "toastXml">;
  readonly open: (target: NavigationRequest) => void;
  readonly withdraw: (momentId: string, groupId: string) => Promise<void>;
  readonly logWarning: (message: string) => void;
}

/** A single live linked computer. Never contact its local poster. */
export interface LinkedPostings {
  readonly source: MachineConnectionSubscribeRequest;
  readonly groupId: string;
  readonly standing: Map<
    string,
    { momentId: string; waiting: boolean; notification: Notification | undefined }
  >;
  readonly isCurrent: () => boolean;
}

/** Delivers and settles a pending entry once, even over repeated projections and a reconnect. */
export class NotificationPoster {
  readonly #options: PosterOptions;
  readonly #standing = new Map<string, Notification | undefined>();
  readonly #decisions = new Map<string, AttentionBannerSettledState>();

  public constructor(options: PosterOptions) {
    this.#options = options;
  }

  /** Revoke a stale click immediately, even when OS history removal is asynchronous. */
  public async reconcileLinked(
    owner: LinkedPostings,
    moments?: ReadonlyMap<string, boolean>,
  ): Promise<void> {
    for (const [id, entry] of owner.standing) {
      if (moments?.get(entry.momentId) === entry.waiting) continue;
      owner.standing.delete(id);
      try {
        await this.#withdraw(id, entry.notification, owner.groupId);
      } catch (error) {
        this.#options.logWarning(`Could not withdraw a notification: ${describeFailure(error)}`);
      }
    }
  }

  public async postLinked(
    owner: LinkedPostings,
    name: string,
    item: BannerEntry,
    banner: DeviceBanner,
  ): Promise<void> {
    await this.#deliver(item, "desktop", { owner, name, banner });
  }

  /** Reconcile withdrawals first. Stop as soon as a newer projection supersedes this one. */
  public async receive(
    client: MainDaemonClient,
    projection: AttentionProjection,
    isCurrent: () => boolean,
  ): Promise<void> {
    const delivery = projection.bannerDelivery;
    if (delivery === undefined) {
      return;
    }
    const current = new Set<string>();
    const pending = new Map<string, BannerEntry>();
    for (const item of projection.items) {
      if (item.trigger === "providerBuild" || item.resolvedAt !== undefined) {
        continue;
      }
      if (item.bannerState === "pending") {
        pending.set(item.id, item);
      }
      if (
        delivery === "desktop" &&
        item.trigger !== "workflowNotify" &&
        (item.bannerState === "posted" || item.bannerState === "pending")
      ) {
        current.add(item.momentId);
        if (item.bannerState === "posted" && !this.#standing.has(item.momentId)) {
          this.#standing.set(item.momentId, undefined);
        }
      }
    }
    for (const entryId of this.#decisions.keys()) {
      if (!pending.has(entryId)) {
        this.#decisions.delete(entryId);
      }
    }
    let withdrawalFailed = false;
    if (delivery === "desktop") {
      for (const [momentId, notification] of this.#standing) {
        if (!isCurrent()) {
          return;
        }
        if (!current.has(momentId)) {
          try {
            await this.#withdraw(momentId, notification);
            this.#standing.delete(momentId);
          } catch (failure) {
            withdrawalFailed = true;
            this.#options.logWarning(
              `Could not withdraw a notification: ${describeFailure(failure)}`,
            );
          }
        }
      }
    }
    for (const [entryId, item] of pending) {
      if (!isCurrent()) {
        return;
      }
      let state = this.#decisions.get(entryId);
      if (state === undefined) {
        state = await this.#deliver(item, delivery);
        this.#decisions.set(entryId, state);
        // Keep the OS result across a reconnect, but settle only if the entry is still pending.
        if (!isCurrent()) return;
      }
      await client.call("attention.banner.settle", { entryId, state });
    }
    if (withdrawalFailed) {
      throw new Error("Retrying the outstanding notification withdrawals.");
    }
  }

  async #withdraw(id: string, notification: Notification | undefined, groupId = id): Promise<void> {
    if (notification) notification.close();
    else if (this.#options.operatingSystem.toastXml) await this.#options.withdraw(id, groupId);
  }

  async #deliver(
    item: BannerEntry,
    delivery: BannerDelivery,
    linked?: { owner: LinkedPostings; name: string; banner: DeviceBanner },
  ): Promise<AttentionBannerSettledState> {
    if (
      delivery === "unavailable" ||
      (item.trigger !== "workflowNotify" && this.#options.isAppVisible())
    ) {
      return "withheld";
    }
    // A service-owned connection keeps the click alive when this process exits.
    if (delivery === "service") {
      return "posted";
    }
    try {
      if (!Notification.isSupported()) {
        return "withheld";
      }
      const target = attentionTarget(item);
      const { momentId, displayName: title } = item;
      const body = linked ? `${item.stateWord} · ${linked.name}` : item.stateWord;
      // Protocol toasts encode only local targets. A live linked click needs
      // its original account and machine and cannot use the local deep link.
      const toastXml = linked
        ? undefined
        : this.#options.operatingSystem.toastXml?.(target, title, body);
      const id = linked?.banner.collapseId ?? momentId;
      const notification = new Notification({
        id,
        groupId: linked?.owner.groupId ?? id,
        ...(linked && { groupTitle: linked.name }),
        title,
        body,
        silent: true,
        ...(toastXml === undefined ? {} : { toastXml }),
      });
      if (linked) {
        const { owner, banner } = linked;
        const entry = {
          momentId,
          waiting: banner.kind === "waitingOnYou",
          notification: notification as Notification | undefined,
        };
        const tracked = item.trigger !== "workflowNotify";
        if (tracked) owner.standing.set(id, entry);
        notification.once("click", () => {
          if (owner.isCurrent() && (!tracked || owner.standing.get(id) === entry))
            this.#options.open({ ...target, source: owner.source });
        });
        notification.once("close", () => {
          entry.notification = undefined;
        });
      } else if (toastXml === undefined) {
        notification.once("click", () => this.#options.open(target));
      }
      await show(notification);
      if (!linked && item.trigger !== "workflowNotify") {
        this.#standing.set(momentId, notification);
        notification.once("close", () => {
          if (this.#standing.get(momentId) === notification) {
            // A toast can leave the screen while its history entry still needs withdrawal.
            this.#standing.set(momentId, undefined);
          }
        });
      }
      return "posted";
    } catch (failure) {
      this.#options.logWarning(`Could not show a notification: ${describeFailure(failure)}`);
      return "withheld";
    }
  }
}

// An OS that never acknowledges the request must not pin a windowless instance indefinitely.
const SHOW_WAIT_MS = 5_000;

async function show(notification: Notification): Promise<void> {
  const shown = Promise.withResolvers<void>();
  const timer = setTimeout(() => {
    shown.reject(new Error("The operating system did not acknowledge the notification."));
  }, SHOW_WAIT_MS);
  notification.once("show", () => shown.resolve());
  notification.once("failed", (_event, message) => shown.reject(new Error(message)));
  try {
    notification.show();
    await shown.promise;
  } finally {
    clearTimeout(timer);
  }
}
