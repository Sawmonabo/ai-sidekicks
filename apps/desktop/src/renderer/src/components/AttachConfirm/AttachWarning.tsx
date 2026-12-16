import "./AttachConfirm.css";

/** Name the consequence of trusting a folder next to the action that grants it. */
export function AttachWarning(props: {
  readonly id: string;
  readonly count: number;
}): React.JSX.Element {
  return (
    <span id={props.id} className="meridian-attach-confirm__warning">
      {props.count === 1
        ? "Attaching trusts this folder · its hooks and tool servers can run"
        : "Attaching trusts each folder · its hooks and tool servers can run"}
    </span>
  );
}
