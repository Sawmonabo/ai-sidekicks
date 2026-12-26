// A projection is a complete snapshot. Keep only the OS handles of moments still standing and
// the decisions whose acknowledgement may be in flight when the service connection changes.

import { Notification } from "electron";
import type { AppLinkTarget } from "@ai-sidekicks/contracts/app-link/target";
import type {
  AttentionBannerSettledState,
  AttentionItem,
  AttentionProjection,
  BannerDelivery,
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
  readonly open: (target: AppLinkTarget) => void;
  readonly withdraw: (momentId: string) => Promise<void>;
  readonly logWarning: (message: string) => void;
}

/** Delivers and settles a pending entry once, even over repeated projections and a reconnect. */
export class NotificationPoster {
  readonly #options: PosterOptions;
  readonly #standing = new Map<string, Notification | undefined>();
  readonly #decisions = new Map<string, AttentionBannerSettledState>();

  public constructor(options: PosterOptions) {
    this.#options = options;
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
            if (notification !== undefined) {
              notification.close();
            } else if (this.#options.operatingSystem.toastXml !== undefined) {
              await this.#options.withdraw(momentId);
            }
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

  async #deliver(
    item: BannerEntry,
    delivery: BannerDelivery,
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
      const { momentId, displayName: title, stateWord: body } = item;
      const toastXml = this.#options.operatingSystem.toastXml?.(target, title, body);
      const notification = new Notification({
        id: momentId,
        groupId: momentId,
        title,
        body,
        silent: true,
        ...(toastXml === undefined ? {} : { toastXml }),
      });
      if (toastXml === undefined) {
        notification.once("click", () => this.#options.open(target));
      }
      await show(notification);
      if (item.trigger !== "workflowNotify") {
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
