import type { WebPushKeys } from "@ai-sidekicks/contracts/device";
import type { NotificationPermission as Permission } from "#shared/preload-api.js";
import type { WebAccount } from "../account.js";
import { decoded, urlText } from "../encoding.js";

/** One registration per browser link. Only the page has the linked credential
 * to refresh the push address. The worker cannot authenticate to the relay. */
export class BrowserSubscription {
  readonly #account: WebAccount;
  #applicationKey: string | undefined;
  #endpoint: string | undefined;
  #registration: ServiceWorkerRegistration | undefined;

  constructor(account: WebAccount) {
    this.#account = account;
  }

  get registration(): ServiceWorkerRegistration | undefined {
    return this.#registration;
  }

  async register(): Promise<void> {
    if (this.#registration || permission() === "unsupported") return;
    await navigator.serviceWorker.register("/worker.js", { type: "module", scope: "/" });
    this.#registration = await navigator.serviceWorker.ready;
  }

  async reconcile(enabled: boolean): Promise<WebPushKeys | undefined> {
    const registration = this.#registration;
    if (!registration) return;
    const account = this.#account;
    let subscription = await registration.pushManager.getSubscription();
    account.signal.throwIfAborted();
    if (!enabled || permission() !== "granted") {
      if (subscription) await subscription.unsubscribe();
      this.#endpoint = undefined;
      return;
    }
    this.#applicationKey ??= (await account.pushKey()).applicationServerKey;
    account.signal.throwIfAborted();
    const previous = subscription?.options.applicationServerKey;
    if (subscription && previous && urlText(new Uint8Array(previous)) !== this.#applicationKey) {
      await subscription.unsubscribe();
      subscription = null;
    }
    account.signal.throwIfAborted();
    subscription ??= await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey: decoded(this.#applicationKey, true),
    });
    const auth = subscription.getKey("auth");
    const publicKey = subscription.getKey("p256dh");
    if (auth?.byteLength !== 16 || publicKey?.byteLength !== 65)
      throw new Error("Missing subscription keys");
    account.signal.throwIfAborted();
    if (this.#endpoint !== subscription.endpoint) {
      await account.pushAddress({ platform: "webPush", address: subscription.endpoint });
      this.#endpoint = subscription.endpoint;
    }
    return { auth: urlText(new Uint8Array(auth)), p256dh: urlText(new Uint8Array(publicKey)) };
  }
}

export function permission(): Permission["state"] {
  if (
    !("serviceWorker" in navigator) ||
    typeof Notification === "undefined" ||
    typeof PushManager === "undefined"
  )
    return "unsupported";
  return Notification.permission === "default" ? "not-determined" : Notification.permission;
}
