import { useState } from "react";
import type { LEAD_CONTROL_NAMES } from "#renderer/hooks/useComposerControls.js";

/** A new draft can also open the model chooser from its first send. */
export interface LeadMenuBinding {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
}

/** One open chooser per lead. Retire it if the model no longer offers that control. */
export function useLeadMenus(
  modelMenu: LeadMenuBinding | undefined,
  available: Readonly<Record<LeadMenu, boolean>>,
  disabled: boolean,
): {
  readonly menu: (name: LeadMenu) => LeadMenuBinding;
  readonly openMenu: (name: LeadMenu) => (() => void) | undefined;
} {
  const [selected, setSelected] = useState<LeadMenu>();
  if (selected && (disabled || !available[selected] || modelMenu?.open)) setSelected(undefined);
  const menu = (name: LeadMenu): LeadMenuBinding => {
    if (name === "model" && modelMenu) return modelMenu;
    return {
      open: selected === name,
      onOpenChange: (open) => {
        if (open && modelMenu?.open) modelMenu.onOpenChange(false);
        setSelected((previous) => (open ? name : previous === name ? undefined : previous));
      },
    };
  };
  return {
    menu,
    openMenu: (name) =>
      !disabled && available[name] ? () => menu(name).onOpenChange(true) : undefined,
  };
}

type LeadMenu = keyof typeof LEAD_CONTROL_NAMES;
