import { Collapsible } from "@base-ui/react/collapsible";
import { useId, type ReactNode } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import type { SettingsControl } from "#renderer/features/settings/types.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";

/** Keep edits mounted and let a settings search open the panel around its destination. */
export function ProviderDisclosure({
  control,
  actions,
  onOpenChange,
  children,
}: {
  readonly control: SettingsControl;
  readonly actions?: ReactNode;
  readonly onOpenChange?: (open: boolean) => void;
  readonly children: ReactNode;
}): React.JSX.Element {
  const hintId = useId();
  return (
    <Collapsible.Root
      className="meridian-settings-provider__disclosure"
      onOpenChange={(open) => onOpenChange?.(open)}
    >
      <div className="meridian-settings-provider__summary">
        <Collapsible.Trigger
          className="meridian-disclosure-trigger meridian-settings-provider__trigger"
          aria-label={control.label}
          aria-describedby={control.hint ? hintId : undefined}
          {...settingsControlAnchor(control)}
        >
          <span className="meridian-settings-provider__chevron">
            <Glyph name="chevron-right" size={GLYPH_SIZE_CHROME} />
          </span>
          <span>{control.label}</span>
          {control.hint && (
            <span id={hintId} className="meridian-settings-provider__hint">
              {control.hint}
            </span>
          )}
        </Collapsible.Trigger>
        {actions}
      </div>
      <Collapsible.Panel hiddenUntilFound>
        <div className="meridian-settings-provider__panel">{children}</div>
      </Collapsible.Panel>
    </Collapsible.Root>
  );
}
