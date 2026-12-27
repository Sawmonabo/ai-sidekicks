import { useEffect, useState } from "react";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";

/** Display stored image bytes and release their address as soon as the picture leaves the screen. */
export function ArtifactPicture({
  bytes,
  alt,
  className,
}: {
  readonly bytes: Uint8Array | Blob;
  readonly alt: string;
  readonly className: string;
}): React.JSX.Element {
  const [address, setAddress] = useState<string>();
  const [failed, setFailed] = useState<string>();
  useEffect(() => {
    const next = URL.createObjectURL(
      bytes instanceof Blob ? bytes : new Blob([new Uint8Array(bytes)]),
    );
    setAddress(next);
    return () => URL.revokeObjectURL(next);
  }, [bytes]);
  if (address !== undefined && failed === address) {
    return <Nothing kind="error" placement="block" title="Couldn't display picture" />;
  }
  return (
    <img
      className={className}
      alt={alt}
      draggable={false}
      src={address}
      onError={() => setFailed(address)}
    />
  );
}
