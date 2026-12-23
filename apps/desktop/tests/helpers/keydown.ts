/** Build a shortcut press with AltGr independent of Alt, which Happy DOM treats as the same key. */
export function shortcutKeydown(init: KeyboardEventInit): KeyboardEvent {
  const event = new KeyboardEvent("keydown", init);
  const modifier = event.getModifierState.bind(event);
  event.getModifierState = (name) =>
    name === "AltGraph" ? init.modifierAltGraph === true : modifier(name);
  return event;
}
