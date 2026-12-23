import "./NumberSlider.css";

import { Slider } from "@base-ui/react/slider";

/** A numeric preference that previews while dragged and commits on release or a key press. */
export function NumberSlider(props: {
  readonly label: string;
  readonly describedBy?: string | undefined;
  readonly valueText: React.AriaAttributes["aria-valuetext"];
  readonly minimum: number;
  readonly maximum: number;
  readonly step: number;
  readonly value: number;
  readonly disabled?: boolean;
  readonly onPreview: (value: number) => void;
  readonly onCommit: (value: number) => void;
  readonly onReset?: () => void;
}): React.JSX.Element {
  return (
    <Slider.Root<number>
      className="meridian-number-slider"
      min={props.minimum}
      max={props.maximum}
      step={props.step}
      value={props.value}
      disabled={props.disabled}
      onValueChange={props.onPreview}
      onValueCommitted={props.onCommit}
    >
      <Slider.Control className="meridian-number-slider__control">
        <Slider.Track className="meridian-number-slider__track">
          <Slider.Indicator className="meridian-number-slider__fill" />
          <Slider.Thumb
            className="meridian-number-slider__thumb"
            aria-label={props.label}
            aria-describedby={props.describedBy}
            aria-valuetext={props.valueText}
            onDoubleClick={props.onReset}
          />
        </Slider.Track>
      </Slider.Control>
    </Slider.Root>
  );
}
