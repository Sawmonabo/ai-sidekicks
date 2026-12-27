import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";

import { ComposerChip } from "../ComposerChip/ComposerChip.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";

/** Toggle between the driver's standard and fast levels, showing why fast is unavailable. */
export function SpeedChip(props: SpeedChipProps): React.JSX.Element {
  const { model, onToggle } = props;
  return (
    <ComposerChip name="Speed" icon="bolt" value={props.word} isSessionValue={props.isSessionValue}>
      {(content) => (
        <HoverLabel
          text={
            props.reset
              ? "Clear this output speed"
              : onToggle !== undefined || model === undefined
                ? undefined
                : `${model.name} has no fast output.`
          }
          textRole="description"
        >
          <button
            type="button"
            className="meridian-composer-chip"
            disabled={props.disabled}
            aria-disabled={onToggle === undefined ? true : undefined}
            onClick={onToggle}
          >
            {content}
          </button>
        </HoverLabel>
      )}
    </ComposerChip>
  );
}

interface SpeedChipProps {
  readonly model: ProviderModel | undefined;
  readonly word: string;
  readonly reset: boolean;
  readonly isSessionValue?: boolean | undefined;
  readonly disabled?: boolean;
  readonly onToggle: (() => void) | undefined;
}
