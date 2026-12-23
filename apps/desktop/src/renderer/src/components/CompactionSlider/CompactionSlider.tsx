import { formatExactPercent } from "#renderer/lib/wire/figures.js";
import { NumberSlider } from "../NumberSlider/NumberSlider.js";

/** Preview a session or provider compaction bound while dragging and save only on release. */
export function CompactionSlider({
  minimum,
  maximum,
  step,
  percent,
  disabled,
  onPreview,
  onCommit,
}: {
  readonly minimum: number;
  readonly maximum: number;
  readonly step: number;
  readonly percent: number;
  readonly disabled: boolean;
  readonly onPreview: (percent: number) => void;
  readonly onCommit: (percent: number) => void;
}): React.JSX.Element {
  // A model's own stop can lie between whole percentages. Reserve the final step for it.
  const lastStep = Math.ceil(maximum);
  return (
    <NumberSlider
      label="Compact automatically at"
      valueText={formatExactPercent(percent)}
      minimum={minimum === maximum ? 0 : minimum}
      maximum={lastStep}
      step={step}
      value={percent === maximum ? lastStep : percent}
      disabled={disabled || minimum === maximum}
      onPreview={(value) => onPreview(Math.min(value, maximum))}
      onCommit={(value) => onCommit(Math.min(value, maximum))}
    />
  );
}
