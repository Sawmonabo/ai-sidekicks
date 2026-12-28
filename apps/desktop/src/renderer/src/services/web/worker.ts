// Module service worker. No fetch interception, response caching, sign-in
// credentials or channel keys. The worker runs even with every window closed.
import {
  notificationRecord,
  ownedBy,
  withNotifications,
} from "#renderer/store/persistence/web-notifications.js";
import {
  closeResolved,
  destination,
  notificationFragment,
  recordDelivery,
  show,
} from "./notifications/display.js";
import { openNotice } from "./notifications/sealed.js";

// The renderer and this entry share DOM declarations. Name only the additional
// service worker APIs used here, without introducing Window into worker code.
interface WindowClient {
  readonly url: string;
  focus(): Promise<WindowClient>;
  postMessage(data: unknown): void;
}

interface Lifetime {
  waitUntil(task: Promise<unknown>): void;
}
interface WorkerEvents {
  push: Lifetime & { data: { arrayBuffer(): ArrayBuffer } | null };
  notificationclick: Lifetime & { notification: Notification };
  pushsubscriptionchange: Lifetime;
}

interface PushWorker {
  readonly registration: ServiceWorkerRegistration;
  readonly clients: {
    matchAll(options: {
      type: "window";
      includeUncontrolled: true;
    }): Promise<readonly WindowClient[]>;
    openWindow(url: string): Promise<WindowClient | null>;
  };
  addEventListener<K extends keyof WorkerEvents>(
    event: K,
    listener: (event: WorkerEvents[K]) => void,
  ): void;
}

const worker = globalThis as unknown as PushWorker;
worker.addEventListener("push", (event) => event.waitUntil(receive(event)));
worker.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(open(event.notification));
});
// Only a signed-in page can register a changed address. An absent page
// reconciles its subscription when the person next opens the app.
worker.addEventListener("pushsubscriptionchange", (event) =>
  event.waitUntil(
    windows().then((clients) => {
      for (const client of clients) client.postMessage({ type: "pushSubscriptionChanged" });
    }),
  ),
);

async function receive(event: WorkerEvents["push"]): Promise<void> {
  const { registration } = worker;
  try {
    const linked = await notificationRecord();
    if (!linked || !event.data) throw new Error("Missing push recipient");
    const notice = await openNotice(linked.recipient, event.data.arrayBuffer());
    const { machineId, web } = notice;
    if (!web || web.decision > web.version) throw new Error("Invalid web update");
    await withNotifications(async () => {
      // A different tab can revoke the link while the payload is opening.
      const record = await notificationRecord();
      if (
        !ownedBy(record, linked) ||
        record.recipient.publicKey !== linked.recipient.publicKey ||
        !record.machines.has(machineId)
      )
        throw new Error("Unlinked machine");
      await show(registration, record, notice, web);
      // A browser push must always display. Failure of optional cleanup or the
      // badge API must not cause a second notification.
      await Promise.allSettled([
        closeResolved(registration, record, machineId, web),
        recordDelivery(record, machineId, web.version, notice.waitingCount, {
          tag: notice.collapseId,
          decision: web.decision,
        }),
      ]);
    });
  } catch {
    await registration.showNotification("A session changed.", { body: "Open the app to see it." });
  }
}

async function windows(): Promise<WindowClient[]> {
  const clients = await worker.clients.matchAll({ type: "window", includeUncontrolled: true });
  return clients.filter(
    (client) => new URL(client.url).pathname === new URL(worker.registration.scope).pathname,
  );
}

async function open(notification: Notification): Promise<void> {
  const target = destination(notification.data);
  const client = (await windows())[0];
  if (client) {
    try {
      await client.focus();
      if (target) client.postMessage(target);
      return;
    } catch {
      // The tab may have closed between enumeration and focus.
    }
  }
  await worker.clients.openWindow(
    worker.registration.scope + (target ? notificationFragment(target) : ""),
  );
}
