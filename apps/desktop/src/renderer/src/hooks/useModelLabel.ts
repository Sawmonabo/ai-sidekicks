import { useState } from "react";

/** Keep only the selected model's last name while its catalog row is missing. */
export function useModelLabel(
  key: string | undefined,
  label: string | undefined,
): string | undefined {
  const [held, setHeld] = useState<{ key: string; label: string }>();
  if (key !== undefined && label !== undefined && (held?.key !== key || held.label !== label)) {
    setHeld({ key, label });
  }
  return label ?? (held?.key === key ? held?.label : undefined);
}
