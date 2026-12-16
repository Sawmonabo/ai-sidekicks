import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** The record's source and current page sit beside the question eyebrow. */
export function QuestionHeader(props: {
  readonly header: string | undefined;
  readonly children?: React.ReactNode;
}): React.JSX.Element {
  return (
    <div className="meridian-input-ask__headline">
      <span className="meridian-input-ask__eyebrow">Question</span>
      {props.header === undefined ? null : (
        <HoverLabel text={props.header} textRole="visible-text">
          <span className="meridian-input-ask__header">{props.header}</span>
        </HoverLabel>
      )}
      {props.children}
    </div>
  );
}
