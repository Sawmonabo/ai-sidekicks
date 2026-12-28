// Browser capabilities live on the device. No URL or clipboard action is sent to the machine.
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";
import type { MachineClock } from "#shared/app-facts.js";
import { copyContent } from "./clipboard.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { HOST_PLATFORM } from "../../platform/live-bridge.js";
import type { WebNotifications } from "../notifications.js";

const USER_AGENT = navigator.userAgent;
const ANDROID = USER_AGENT.includes("Android");
const TOUCH_APPLE = HOST_PLATFORM === "darwin" && navigator.maxTouchPoints > 0;

/** Linked devices use a human-readable name, separate from the keyboard convention. */
export const BROWSER_NAME: string = TOUCH_APPLE
  ? /iPhone/u.test(USER_AGENT)
    ? "iPhone"
    : "iPad"
  : ANDROID
    ? "Android browser"
    : HOST_PLATFORM === "darwin"
      ? "Mac browser"
      : HOST_PLATFORM === "win32"
        ? "Windows browser"
        : "Linux browser";

/** Some mobile pickers expose webkitdirectory while silently returning one file. */
export const BROWSER_PICKS_FOLDERS: boolean = canPickFolder();

/** Web Push on iOS needs a Home Screen app. Never offer it from an installed instance. */
export function canOfferHomeScreen(): boolean {
  return (
    TOUCH_APPLE &&
    !matchMedia("(display-mode: standalone)").matches &&
    !("standalone" in navigator && navigator.standalone)
  );
}

/** Use the device's clock, language and input platform for every machine. */
export function webApp(signal: AbortSignal): PlatformBridge["app"] {
  // WebKit does not reveal installed memory. Use the low-memory device budget there.
  const memory =
    "deviceMemory" in navigator && typeof navigator.deviceMemory === "number"
      ? navigator.deviceMemory
      : 1;
  return {
    version: __WEB_VERSION__,
    platform: HOST_PLATFORM,
    hostWords: { device: "This device", reveal: "Show in folder" },
    hasPrimarySelection: false,
    locale: navigator.language,
    ...machineClock(),
    physicalMemoryBytes: memory * 1024 ** 3,
    subscribeMachineClock: (handler) => {
      const update = (): void => handler(machineClock());
      window.addEventListener("languagechange", update, { signal });
      update();
      return () => window.removeEventListener("languagechange", update);
    },
  };
}

/** Editor choices come from the selected computer. Opening an editor belongs to its desktop. */
export function webNative(
  notifications: WebNotifications,
  listEditors: PlatformBridge["native"]["listEditors"],
): PlatformBridge["native"] {
  return {
    listEditors,
    readClipboardText: () => navigator.clipboard.readText(),
    copyContent,
    copyToClipboard: async (content, selection) => {
      if (selection) throw new Error("This browser has no selection clipboard.");
      await copyContent(content);
    },
    getNotificationPermission: () => notifications.getNotificationPermission(),
    openExternal: async (target) => {
      if (typeof target !== "string") throw new Error("This action belongs to the desktop.");
      const address = new URL(target);
      if (webAddressFault(address) !== null)
        throw new Error("Only web addresses can open in the browser.");
      const link = document.createElement("a");
      link.href = address.href;
      link.rel = "noopener noreferrer";
      link.target = "_blank";
      link.click();
    },
  };
}

function canPickFolder(): boolean {
  if (
    /iPhone|iPad|iPod/u.test(USER_AGENT) ||
    (/Macintosh/u.test(USER_AGENT) && navigator.maxTouchPoints > 1)
  ) {
    const version = /OS (\d+)_(\d+)/u.exec(USER_AGENT) ?? /Version\/(\d+)\.(\d+)/u.exec(USER_AGENT);
    return (
      version !== null &&
      (Number(version[1]) > 18 || (Number(version[1]) === 18 && Number(version[2]) >= 4))
    );
  }
  if (!ANDROID) return true;
  const samsung = /SamsungBrowser\/(\d+)/u.exec(USER_AGENT);
  if (samsung) return Number(samsung[1]) >= 29;
  const firefox = /Firefox\/(\d+)/u.exec(USER_AGENT);
  if (firefox) return Number(firefox[1]) >= 142;
  return Number(/Chrome\/(\d+)/u.exec(USER_AGENT)?.[1]) >= 132;
}

function machineClock(): MachineClock {
  const { locale, hour12 } = new Intl.DateTimeFormat(undefined, {
    hour: "numeric",
  }).resolvedOptions();
  return { regionLocale: locale, hourCycle: hour12 ? "h12" : "h23" };
}
