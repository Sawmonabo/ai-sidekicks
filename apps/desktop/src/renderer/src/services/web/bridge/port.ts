import type { PreviewSharedPort } from "@ai-sidekicks/contracts/preview/port";
import type { WebMachine } from "../channel.js";

/** Reserve the new tab during the actual press. Only the checked one-time address
 * returned by the selected computer can leave this otherwise empty document. */
export async function openPortTab(
  machine: WebMachine,
  port: PreviewSharedPort["port"],
  destination: URL | undefined,
  signal: AbortSignal,
  current: () => boolean,
): Promise<void> {
  const tab = window.open("about:blank", "_blank");
  if (!tab) throw new Error("Couldn’t open a new tab.");
  const reserved = tab.document;
  const owned = (): boolean => {
    // Navigation by the person, including a different origin, ends our claim.
    try {
      return !tab.closed && tab.document === reserved && tab.location.href === "about:blank";
    } catch {
      return false;
    }
  };
  try {
    tab.opener = null;
    const address = await machine.issuePortTicket(port, signal, destination);
    if (!owned() || !current()) throw new Error("The shared port is no longer available.");
    tab.location.replace(address);
  } catch (error) {
    if (owned()) tab.close();
    throw error;
  }
}
