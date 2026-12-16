import { session, type Session } from "electron";
import type { PreviewCookie } from "@ai-sidekicks/contracts/preview/page-host";
import type { MainDaemonClient } from "../daemon/client/process.js";

const PERSISTENT = "persist:preview";

/** Remember site data takes effect on the next desktop launch, before creating any page. */
export async function openPartition(client: MainDaemonClient): Promise<Session> {
  const { settings } = await client.call("machine.settings.read", {});
  if (!settings.rememberSiteData) await forgetSavedSites();
  const partition = session.fromPartition(settings.rememberSiteData ? PERSISTENT : "preview");
  partition.setPermissionCheckHandler(() => false);
  partition.setPermissionRequestHandler((_document, _permission, answer) => {
    answer(false);
  });
  return partition;
}

/** Remove any storage left by a prior launch with persistence enabled. */
export function forgetSavedSites(): Promise<void> {
  return session.fromPartition(PERSISTENT).clearData();
}

/** Only the private page-host channel can read the cookie jar. */
export async function cookiesOf(partition: Session, domain?: string): Promise<PreviewCookie[]> {
  const cookies = await partition.cookies.get(domain === undefined ? {} : { domain });
  return cookies.map((cookie) => ({
    name: cookie.name,
    value: cookie.value,
    domain: cookie.domain ?? "",
    path: cookie.path ?? "/",
    expires: cookie.expirationDate ?? -1,
    httpOnly: cookie.httpOnly ?? false,
    secure: cookie.secure ?? false,
    sameSite:
      cookie.sameSite === "strict"
        ? "Strict"
        : cookie.sameSite === "no_restriction"
          ? "None"
          : "Lax",
  }));
}

/** Keep host-only cookies scoped to their original site and session cookies unpersisted. */
export async function writeCookies(partition: Session, cookies: PreviewCookie[]): Promise<number> {
  for (const cookie of cookies) {
    const { domain, path, secure, httpOnly, name, value, expires, sameSite } = cookie;
    const protocol = secure ? "https:" : "http:";
    const host = domain.replace(/^\./u, "");
    await partition.cookies.set({
      url: `${protocol}//${host}${path}`,
      name,
      value,
      path,
      secure,
      httpOnly,
      ...(domain.startsWith(".") ? { domain } : {}),
      ...(expires === -1 ? {} : { expirationDate: expires }),
      sameSite: sameSite === "Strict" ? "strict" : sameSite === "None" ? "no_restriction" : "lax",
    });
  }
  await partition.cookies.flushStore();
  return cookies.length;
}
