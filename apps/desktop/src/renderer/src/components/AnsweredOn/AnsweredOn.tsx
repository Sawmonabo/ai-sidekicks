import "./AnsweredOn.css";

import { formatWireString } from "#renderer/lib/wire/figures.js";
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";

/** A different window answered. Keep the ordinary receipt while the name is unavailable. */
export function AnsweredOn({
  deviceId,
  children,
}: {
  readonly deviceId: string;
  readonly children?: React.ReactNode;
}): React.JSX.Element | null {
  const name = useDeviceName(deviceId);
  if (name === undefined) return children === undefined ? null : <>{children}</>;
  return <p className="meridian-answered-on">Answered on {formatWireString(name)}</p>;
}
