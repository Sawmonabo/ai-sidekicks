/** A single TCP port. Browsers accept exponent forms on number fields, but ports use digits. */
export const PORT_FIELD = {
  type: "number",
  inputMode: "numeric",
  min: 1,
  max: 65535,
  step: 1,
  required: true,
} as const;

/** The exact number entered, or no number if the field needs correction. */
export function readPort(field: HTMLInputElement): number | undefined {
  return field.validity.valid && /^\d+$/.test(field.value) ? field.valueAsNumber : undefined;
}
