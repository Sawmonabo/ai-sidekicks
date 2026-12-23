import "./UserMessageBubble.css";

/** The person's words and files, from the first press through delivery. Files stand on their own. */
export function UserMessageBubble(props: {
  readonly children?: React.ReactNode;
  readonly files?: React.ReactNode;
  readonly isWaiting?: boolean;
  readonly grip?: React.ReactNode;
}): React.JSX.Element {
  const hasWords = props.children !== undefined && props.children !== null;
  return (
    <div className="meridian-transcript-user-message">
      <div className="meridian-transcript-user-message__line">
        {props.grip === undefined ? null : (
          <span className="meridian-transcript-user-message__grip meridian-transcript-row-layout__revealed">
            {props.grip}
          </span>
        )}
        {hasWords ? (
          <div className="meridian-transcript-user-message__bubble" data-waiting={props.isWaiting}>
            {props.children}
          </div>
        ) : (
          <div className="meridian-transcript-user-message__files">{props.files}</div>
        )}
      </div>
      {hasWords ? props.files : null}
    </div>
  );
}
