import { Popover } from "@base-ui/react/popover";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { GLYPH_SIZE_ROW, type GlyphName } from "#renderer/styles/glyphs.js";
import { actionButtonClasses } from "./ActionButton.js";

/** An action's anchored form. A controlled form can stay open on refusal and close on success. */
export function WorkflowPopover(props: {
  readonly label: string;
  readonly title?: string;
  readonly glyph?: GlyphName | undefined;
  readonly className?: string | undefined;
  readonly primary?: boolean;
  readonly disabled?: boolean;
  readonly open?: boolean;
  readonly onOpenChange?: (open: boolean) => void;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  return (
    <Popover.Root open={props.open} onOpenChange={props.onOpenChange}>
      <Popover.Trigger
        disabled={props.disabled}
        className={actionButtonClasses(props.primary ? "primary" : "outline", props.className)}
      >
        {props.glyph !== undefined && <Glyph name={props.glyph} size={GLYPH_SIZE_ROW} />}
        {props.label}
      </Popover.Trigger>
      <OverlayPopoverPopup className="meridian-workflow-popup">
        <div ref={scroll} className="meridian-workflow-popup__content">
          <Popover.Title>{props.title ?? props.label}</Popover.Title>
          {props.children}
        </div>
      </OverlayPopoverPopup>
    </Popover.Root>
  );
}
