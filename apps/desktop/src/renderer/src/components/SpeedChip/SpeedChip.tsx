import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";

import { ComposerChip } from "../ComposerChip/ComposerChip.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";

/** Toggle between the driver's standard and fast levels, showing why fast is unavailable. */
export function SpeedChip(props: SpeedChipProps): React.JSX.Element {
  const { model, levels } = props;
  const standard = levels?.[0];
  const fast = levels?.at(-1);
  const canSwitch =
    model?.fast && standard !== undefined && fast !== undefined && standard !== fast;
  const isFast = canSwitch && props.chosenLevel === fast;
  return (
    <ComposerChip name="Speed" icon="bolt" value={isFast ? "Fast" : "Standard"}>
      {(content) => (
        <HoverLabel
          text={canSwitch || model === undefined ? undefined : `${model.name} has no fast output`}
          textRole="description"
        >
          <button
            type="button"
            className="meridian-composer-chip"
            disabled={props.disabled}
            aria-disabled={canSwitch ? undefined : true}
            onClick={canSwitch ? () => props.onChange(isFast ? standard : fast) : undefined}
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
  readonly levels: readonly string[] | undefined;
  readonly chosenLevel: string | undefined;
  readonly disabled?: boolean;
  readonly onChange: (level: string) => void;
}
