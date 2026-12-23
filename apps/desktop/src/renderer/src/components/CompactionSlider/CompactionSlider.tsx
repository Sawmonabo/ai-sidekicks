import { Slider } from "@base-ui/react/slider";
import { formatExactPercent } from "#renderer/lib/wire/figures.js";
import "./CompactionSlider.css";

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
    <Slider.Root<number>
      className="meridian-compaction-slider"
      min={minimum === maximum ? 0 : minimum}
      max={lastStep}
      step={step}
      value={percent === maximum ? lastStep : percent}
      disabled={disabled || minimum === maximum}
      onValueChange={(value) => onPreview(Math.min(value, maximum))}
      onValueCommitted={(value) => onCommit(Math.min(value, maximum))}
    >
      <Slider.Control className="meridian-compaction-slider__control">
        <Slider.Track className="meridian-compaction-slider__track">
          <Slider.Indicator className="meridian-compaction-slider__fill" />
          <Slider.Thumb
            className="meridian-compaction-slider__thumb"
            aria-label="Compact automatically at"
            aria-valuetext={formatExactPercent(percent)}
          />
        </Slider.Track>
      </Slider.Control>
    </Slider.Root>
  );
}
