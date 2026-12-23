import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** Keep the prompt beside its source and page count. A workflow supplies its own title. */
export function QuestionHeader(props: {
  readonly header: string | undefined;
  readonly title?: string;
  readonly children?: React.ReactNode;
}): React.JSX.Element {
  return (
    <header className="meridian-composer-prompt__heading">
      <span className="meridian-composer-prompt__eyebrow">Question</span>
      {props.header === undefined ? null : (
        <HoverLabel text={props.header} textRole="visible-text">
          <span className="meridian-input-ask__header">{props.header}</span>
        </HoverLabel>
      )}
      {props.children}
      {props.title === undefined ? null : (
        <h3 className="meridian-composer-prompt__title">{props.title}</h3>
      )}
    </header>
  );
}
