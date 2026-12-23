import { formatPaintedHex } from "#shared/color.js";
import { SYSTEM_SCHEME_PREFERENCE, type SchemePreference } from "#shared/color-scheme.js";
import type { ColorRole } from "#shared/theme/palette.js";
import { THEME_PALETTES, type AppearanceTheme } from "#shared/theme/registry.js";

/** Theme swatches follow the window. The System tile previews both halves of the chosen theme. */
export function Swatch({
  theme,
  scheme,
}: {
  readonly theme: AppearanceTheme;
  readonly scheme?: SchemePreference;
}): React.JSX.Element {
  const colors = THEME_PALETTES[theme].colors;
  const isSplit = scheme === SYSTEM_SCHEME_PREFERENCE;
  function color(role: ColorRole, side: "left" | "right"): string {
    const pair = colors[role];
    if (scheme === undefined) {
      return `light-dark(${formatPaintedHex(pair.light)}, ${formatPaintedHex(pair.dark)})`;
    }
    if (scheme === SYSTEM_SCHEME_PREFERENCE) {
      return formatPaintedHex(side === "left" ? pair.light : pair.dark);
    }
    return formatPaintedHex(pair[scheme]);
  }
  return (
    <svg aria-hidden="true" className="meridian-settings-appearance__preview" viewBox="0 0 120 60">
      <rect width="120" height="60" fill={color("ground", "right")} />
      <rect width={isSplit ? 60 : 36} height="60" fill={color("surface", "left")} />
      <rect x="7" y="10" width="20" height="4" rx="2" fill={color("accent", "left")} />
      <rect x="7" y="20" width="16" height="4" rx="2" fill={color("text-muted", "left")} />
      <rect x="7" y="30" width="22" height="4" rx="2" fill={color("text-faint", "left")} />
      <svg x={isSplit ? 62 : 38} y="6" width={isSplit ? 56 : 80} height="48" viewBox="0 0 80 48">
        <rect x="4" width="72" height="48" rx="5" fill={color("surface-raised", "right")} />
        <rect x="12" y="8" width="36" height="4" rx="2" fill={color("text", "right")} />
        <rect x="12" y="17" width="56" height="4" rx="2" fill={color("text-muted", "right")} />
        <rect x="12" y="26" width="44" height="4" rx="2" fill={color("text-faint", "right")} />
        <rect x="12" y="35" width="24" height="4" rx="2" fill={color("accent", "right")} />
      </svg>
    </svg>
  );
}
