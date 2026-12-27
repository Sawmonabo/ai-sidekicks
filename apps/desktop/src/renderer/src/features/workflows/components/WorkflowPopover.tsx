import { Popover } from "@base-ui/react/popover";
import { useContext } from "react";
import { WorkflowServiceReadyContext } from "../service-ready.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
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
  const ready = useContext(WorkflowServiceReadyContext);
  return (
    <Popover.Root open={props.open} onOpenChange={ready ? props.onOpenChange : undefined}>
      <Popover.Trigger
        disabled={!ready || props.disabled}
        className={actionButtonClasses(props.primary ? "primary" : "outline", props.className)}
      >
        {props.glyph !== undefined && <Glyph name={props.glyph} />}
        {props.label}
      </Popover.Trigger>
      <OverlayPopoverPopup className="meridian-workflow-popup" inert={!ready}>
        <div ref={scroll} className="meridian-workflow-popup__content">
          <Popover.Title>{props.title ?? props.label}</Popover.Title>
          {props.children}
        </div>
      </OverlayPopoverPopup>
    </Popover.Root>
  );
}
