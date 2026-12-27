/** Reads an exact unsigned decimal CLI argument. Signs, whitespace and exponents are invalid. */
export function decimalInteger(argument) {
  if (!/^[0-9]+$/.test(argument)) return undefined;
  const number = Number(argument);
  return Number.isSafeInteger(number) ? number : undefined;
}
