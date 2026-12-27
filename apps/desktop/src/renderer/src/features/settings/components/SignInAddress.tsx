import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

/** The browser address for a pending sign-in or link, selectable and copyable in one press. */
export function SignInAddress({
  address,
  label = "Sign-in address",
  copyLabel = "Copy",
}: {
  readonly address: string;
  readonly label?: string;
  readonly copyLabel?: string;
}): React.JSX.Element {
  const clipboardCopy = useClipboardCopy({ text: address });
  return (
    <>
      <input
        className="meridian-form__input meridian-form__input--wire"
        readOnly
        value={address}
        aria-label={label}
      />
      <CopyButton label={copyLabel} clipboardCopy={clipboardCopy} />
    </>
  );
}
