import { FileReadFailure } from "#renderer/components/Nothing/FileReadFailure.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { FILE_CHANGED, FILE_UNREADABLE } from "./working-reader.js";

/** A stale index needs a fresh open. Other failures can retry just the requested bytes. */
export function FileWindowFailure({
  failure,
  retry,
  reload,
}: {
  readonly failure: Refusal;
  readonly retry: () => void;
  readonly reload?: (() => void) | undefined;
}): React.JSX.Element {
  if (failure.origin === "review") {
    if (failure.code === FILE_UNREADABLE) return <p>{failure.detail}</p>;
    if (failure.code === FILE_CHANGED) {
      return (
        <Nothing
          kind="error"
          placement="block"
          title={failure.detail}
          action={
            <button type="button" className="meridian-clickable-word" onClick={reload ?? retry}>
              Reload
            </button>
          }
          attempt={failure}
        />
      );
    }
  }
  return <FileReadFailure failure={failure} retry={retry} />;
}
