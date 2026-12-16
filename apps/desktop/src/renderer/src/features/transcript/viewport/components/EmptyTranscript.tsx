// What an empty transcript window draws: one line saying the transcript is empty.

import { Nothing } from "#renderer/components/Nothing/Nothing.js";

/** The window with nothing in it. */
export function EmptyTranscript(props: { readonly title?: string | undefined }): React.JSX.Element {
  return <Nothing kind="empty" placement="block" title={props.title ?? "No messages yet"} />;
}
