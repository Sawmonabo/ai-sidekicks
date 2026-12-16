// The screen registry draws this empty frame only while loading a route’s module.

import { ScreenNotice } from "#renderer/components/ScreenNotice/ScreenNotice.js";

/** The route's frame before its screen. */
export function PendingScreenBody(): React.JSX.Element {
  return <ScreenNotice />;
}
