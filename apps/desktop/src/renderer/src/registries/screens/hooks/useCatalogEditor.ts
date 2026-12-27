import { useState } from "react";

/** Keep an opened editor under the boot cover without admitting a new subject there. */
export function useCatalogEditor(key: string | undefined, hasServiceAnswered: boolean): boolean {
  const [opened, setOpened] = useState<string>();
  const current = hasServiceAnswered || opened === key ? key : undefined;
  if (opened !== current) setOpened(current);
  return current !== undefined;
}
