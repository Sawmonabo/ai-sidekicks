import { Popover } from "@base-ui/react/popover";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";

/** An action's anchored form. A controlled form can stay open on refusal and close on success. */
export function WorkflowPopover(props: {
  readonly label: string;
  readonly title?: string;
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
        className={`meridian-action-button meridian-action-button--small ${props.primary ? "meridian-accent-fill" : "meridian-action-button--outline"}`}
      >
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
