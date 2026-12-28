import "./NumberSlider.css";

import { Slider } from "@base-ui/react/slider";
import { useLayoutEffect, useRef } from "react";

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
  readonly onCancel?: () => void;
  readonly onCommit: (value: number) => void;
  readonly onReset?: () => void;
}): React.JSX.Element {
  const drag = useRef<AbortController | undefined>(undefined);
  useLayoutEffect(() => stopTracking, []);

  function stopTracking(): void {
    drag.current?.abort();
    drag.current = undefined;
  }

  function cancel(): void {
    if (!drag.current) return;
    stopTracking();
    props.onCancel?.();
  }

  function start(control: HTMLElement): void {
    const owner = control.ownerDocument.defaultView;
    if (!owner || !props.onCancel || props.disabled) return;
    stopTracking();
    const listeners = new owner.AbortController();
    drag.current = listeners;
    const { signal } = listeners;
    owner.addEventListener("blur", cancel, { signal });
    owner.addEventListener("pagehide", cancel, { signal });
    // An unchanged press gets no commit. Release its listeners after the document handles it.
    owner.addEventListener("pointerup", cancel, { signal });
    owner.addEventListener("touchend", cancel, { signal });
    owner.addEventListener(
      "keydown",
      (event) => {
        if (event.key !== "Escape") return;
        event.preventDefault();
        event.stopPropagation();
        cancel();
      },
      { signal, capture: true },
    );
  }

  return (
    <Slider.Root<number>
      className="meridian-number-slider"
      min={props.minimum}
      max={props.maximum}
      step={props.step}
      value={props.value}
      disabled={props.disabled}
      onValueChange={(value, details) => {
        if (
          props.onCancel &&
          !drag.current &&
          (details.reason === "drag" || details.reason === "track-press")
        ) {
          details.cancel();
          return;
        }
        props.onPreview(value);
      }}
      onValueCommitted={(value, details) => {
        // Base UI can finish a canceled drag on the next movement with no buttons held.
        if (props.onCancel) {
          const { type } = details.event;
          if (type === "pointermove") {
            cancel();
            return;
          }
          if ((type === "pointerup" || type === "touchend") && !drag.current) return;
          stopTracking();
        }
        props.onCommit(value);
      }}
    >
      <Slider.Control
        className="meridian-number-slider__control"
        onPointerDownCapture={(event) => {
          if (event.button === 0) start(event.currentTarget);
        }}
        onTouchStartCapture={(event) => start(event.currentTarget)}
        onPointerCancel={cancel}
        onTouchCancel={cancel}
        onLostPointerCapture={(event) => {
          if (event.target === event.currentTarget) cancel();
        }}
      >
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
