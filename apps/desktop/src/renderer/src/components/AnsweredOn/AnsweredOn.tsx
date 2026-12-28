import "./AnsweredOn.css";

import { formatWireString } from "#renderer/lib/wire/figures.js";

/** A different window answered. Keep the ordinary receipt while the name is unavailable. */
export function AnsweredOn({
  name,
  children,
}: {
  readonly name: string | undefined;
  readonly children?: React.ReactNode;
}): React.JSX.Element | null {
  if (name === undefined) return children === undefined ? null : <>{children}</>;
  return <p className="meridian-answered-on">Answered on {formatWireString(name)}</p>;
}
