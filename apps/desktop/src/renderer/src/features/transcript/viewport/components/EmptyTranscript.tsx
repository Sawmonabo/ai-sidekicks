import { LogoMark } from "#renderer/components/LogoMark/LogoMark.js";
import "./EmptyTranscript.css";

/** The mark stays with a new draft until the first message appears. */
export function EmptyTranscript(props: {
  readonly title?: string | undefined;
  readonly isDraft?: boolean;
}): React.JSX.Element {
  return (
    <p className="meridian-empty-transcript" data-draft={props.isDraft}>
      {props.isDraft && <LogoMark />}
      {props.title ?? "No messages yet"}
    </p>
  );
}
