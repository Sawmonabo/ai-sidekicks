import { copyContent } from "#renderer/services/web/bridge/clipboard.js";
import type { Clock } from "#renderer/lib/clock.js";
import {
  CopyButton,
  type ClipboardCopy,
  type ClipboardCopyStatus,
  type CopyButtonLook,
} from "#renderer/components/CopyButton/CopyButton.js";
import {
  useClipboardCopy,
  useClipboardWrite,
} from "#renderer/services/platform/hooks/useClipboardCopy.js";

/** The browser address for a pending sign-in or link, selectable and copyable in one press. */
export function SignInAddress({
  onCopy,
  ...props
}: AddressProps & {
  readonly onCopy?: (status: Exclude<ClipboardCopyStatus, "rest">) => void;
}): React.JSX.Element {
  const clipboardCopy = useClipboardCopy({ text: props.address }, onCopy);
  return <Address {...props} clipboardCopy={clipboardCopy} />;
}

/** Copy a standalone browser address using the browser's own clipboard. */
export function BrowserAddress({
  clock,
  ...props
}: AddressProps & { readonly clock: Clock }): React.JSX.Element {
  const clipboardCopy = useClipboardWrite(clock, async () => {
    await copyContent({ text: props.address });
    return true;
  });
  return <Address {...props} clipboardCopy={clipboardCopy} />;
}

interface AddressProps {
  readonly address: string;
  readonly label?: string;
  readonly copyLabel?: string;
  readonly copyLook?: CopyButtonLook;
}

function Address({
  address,
  label = "Sign-in address",
  copyLabel = "Copy",
  copyLook = "trigger",
  clipboardCopy,
}: AddressProps & { readonly clipboardCopy: ClipboardCopy }): React.JSX.Element {
  return (
    <>
      <input
        className="meridian-form__input meridian-form__input--wire"
        readOnly
        value={address}
        aria-label={label}
      />
      <CopyButton label={copyLabel} look={copyLook} clipboardCopy={clipboardCopy} />
    </>
  );
}
