import { useId } from "react";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { WireFigure } from "../WireFigure/WireFigure.js";
import { AttachWarning } from "./AttachWarning.js";
import "./AttachConfirm.css";

/** Confirm project trust in place, with a folder name or the number of projects to attach. */
export function AttachConfirm(props: {
  readonly title: string;
  readonly count: number;
  readonly action: "Attach" | "Import";
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}): React.JSX.Element {
  const confirm = useInlineConfirm(props.onCancel, "last-button");
  const titleId = useId();
  const warningId = useId();
  return (
    <div
      {...confirm}
      role="group"
      aria-labelledby={titleId}
      aria-describedby={warningId}
      className="meridian-attach-confirm"
    >
      <span id={titleId}>
        {props.action === "Attach" ? <WireFigure value={props.title} /> : props.title}
      </span>
      <AttachWarning id={warningId} count={props.count} />
      <div className="meridian-attach-confirm__actions">
        <button type="button" className="meridian-disclosure-trigger" onClick={props.onCancel}>
          Cancel
        </button>
        <button
          type="button"
          className="meridian-action-button meridian-action-button--regular meridian-action-button--raised"
          aria-describedby={warningId}
          onClick={props.onConfirm}
        >
          {props.action}
        </button>
      </div>
    </div>
  );
}
