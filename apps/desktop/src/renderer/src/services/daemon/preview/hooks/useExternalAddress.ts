import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";
import { isLocalServer, localServerPort } from "#renderer/lib/text/printed-address.js";
import { useSharedPorts } from "../../hooks/useSharedPorts.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { RemotePageSource } from "#renderer/components/RemotePage/source.js";

/** Both Preview handoffs use the same live listener. Reading its list must
 * never remount the page or move the input owner. */
export function useExternalAddress(
  bridge: PlatformBridge,
  source: RemotePageSource | undefined,
  address: string | undefined,
): (() => void) | undefined {
  const url = source && address ? URL.parse(address) : null;
  const port = url && localServerPort(url);
  const { reply, opener } = useSharedPorts(bridge, !!port);
  if (!source || !url || webAddressFault(url) !== null) return undefined;
  if (!isLocalServer(url)) return source.external(() => bridge.native.openExternal(url.href));
  const entry = reply?.status === "served" && reply.value.ports.find((row) => row.port === port);
  const open = entry ? opener(entry, url) : undefined;
  return open && source.external(open);
}
