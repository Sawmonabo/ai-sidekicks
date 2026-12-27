import { useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";

/** Keep one transcript action unavailable while it runs and announce a refusal in place. */
export function TranscriptAction({
  label,
  act,
  first = false,
  disabled = false,
}: {
  readonly label: string;
  readonly act: () => Promise<string | undefined>;
  readonly first?: boolean;
  readonly disabled?: boolean;
}): React.JSX.Element {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  return (
    <>
      {!first && " · "}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={pending || disabled}
        onClick={() => {
          setPending(true);
          setFailure(undefined);
          void act()
            .then(setFailure)
            .finally(() => setPending(false));
        }}
      >
        {label}
      </button>
      {failure === undefined ? null : (
        <AnnouncedLine element="span" words={failure} politeness="assertive" />
      )}
    </>
  );
}
