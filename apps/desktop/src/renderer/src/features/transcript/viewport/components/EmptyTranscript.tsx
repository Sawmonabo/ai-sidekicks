// What an empty transcript window draws: one line saying the transcript is empty.

import "./EmptyTranscript.css";

/** The window with nothing in it. */
export function EmptyTranscript(props: { readonly title?: string | undefined }): React.JSX.Element {
  return <p className="meridian-empty-transcript">{props.title ?? "No messages yet"}</p>;
}
