import { Button } from "@base-ui/react/button";

/** How a workflows action button stands out: outlined, filled with the accent, or raised. */
export type ActionButtonTone = "outline" | "primary" | "raised";

/**
 * A workflow action uses the shared button treatment and defaults to the smaller toolbar size.
 * `focusableWhenDisabled` keeps the action in the tab order so its reason can be reached.
 */
export function ActionButton(
  props: Omit<React.ComponentPropsWithoutRef<"button">, "type"> & {
    readonly tone?: ActionButtonTone;
    readonly size?: "regular" | "small";
    readonly type?: "button" | "submit";
    readonly focusableWhenDisabled?: boolean;
  },
): React.JSX.Element {
  const { tone = "outline", type = "button", size = "small", className, ...buttonProps } = props;
  return (
    <Button
      {...buttonProps}
      type={type}
      className={
        `meridian-action-button meridian-action-button--${size} ${TONE_CLASSES[tone]}` +
        (className === undefined ? "" : ` ${className}`)
      }
    />
  );
}

const TONE_CLASSES: Record<ActionButtonTone, string> = {
  outline: "meridian-action-button--outline",
  primary: "meridian-accent-fill",
  raised: "meridian-action-button--raised",
};
