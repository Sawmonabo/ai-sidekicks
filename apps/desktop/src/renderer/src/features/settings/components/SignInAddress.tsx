import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

/** The browser address for a pending sign-in, selectable and copyable in one press. */
export function SignInAddress({ address }: { readonly address: string }): React.JSX.Element {
  const clipboardCopy = useClipboardCopy({ text: address });
  return (
    <>
      <input
        className="meridian-form__input meridian-form__input--wire"
        readOnly
        value={address}
        aria-label="Sign-in address"
      />
      <CopyButton label="Copy" clipboardCopy={clipboardCopy} />
    </>
  );
}
