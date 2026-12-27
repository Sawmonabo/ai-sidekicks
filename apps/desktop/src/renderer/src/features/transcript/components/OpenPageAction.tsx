import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { TranscriptAction } from "./TranscriptAction.js";

/** A change of page retires even a pending open and its eventual result. */
export function OpenPageAction({
  address,
  label,
  failure,
}: {
  readonly address: string;
  readonly label: string;
  readonly failure: string;
}): React.JSX.Element {
  const { native } = usePlatformBridge();
  return (
    <TranscriptAction
      key={address}
      first
      label={label}
      act={async () => {
        try {
          await native.openExternal(address);
          return undefined;
        } catch {
          return failure;
        }
      }}
    />
  );
}
