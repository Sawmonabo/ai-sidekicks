import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { TryAgainButton } from "../TryAgainButton/TryAgainButton.js";
import { Nothing } from "./Nothing.js";

/** A failed file read retries in place, with the same wording across panes and dialogs. */
export function FileReadFailure({
  failure,
  retry,
}: {
  readonly failure: Refusal;
  readonly retry: (() => void) | undefined;
}): React.JSX.Element {
  return (
    <Nothing
      kind="error"
      placement="block"
      title="Couldn't load file"
      action={retry && <TryAgainButton onPress={retry} />}
      attempt={failure}
    />
  );
}
