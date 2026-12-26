// Compile-time icon resolution, one plugin for every consumer. `~icons/tabler/<name>` and
// `~icons/signature/<name>` both resolve here, are compiled to a React component by `@svgr`, and
// leave with the same stroke contract.
//
// The renderer is compiled by the build (`electron.vite.config.ts`) and by every Vitest tier
// (`tier-projects.ts`), and both call this function with no options of their own. An icon that
// resolved in one and not the other would fail at import with an unplaceable specifier, and two
// copies of the stroke contract would drift silently, since a face is legible at any weight.
//
// Tabler sets presentation on the drawing elements. Those attributes would win over the
// app's root stroke settings, so strip them before applying the shared contract. The glyph
// sheet makes the stroke non-scaling on the drawing elements of both collections.
//
// Both collections are custom collections on purpose: `unplugin-icons` applies `transform` only to
// a custom collection (measured: `@iconify/utils`' `getCustomIcon` is its only caller), so loading
// Tabler through `ExternalPackageIconLoader` lets one normalization reach both. Signature faces
// load through `FileSystemIconLoader` over `src/renderer/src/assets/icons/signature`, so adding
// one is adding a file.

import { fileURLToPath } from "node:url";

import { type Plugin as SvgrPlugin, transform as svgToReactComponent } from "@svgr/core";
import jsxPluginModule from "@svgr/plugin-jsx";
import { ExternalPackageIconLoader, FileSystemIconLoader } from "unplugin-icons/loaders";
import Icons from "unplugin-icons/vite";
import type { Plugin } from "vitest/config";

import { GLYPH_STROKE_WIDTH } from "#renderer/styles/glyphs.ts";

/**
 * The `@svgr` JSX emitter as a value, correcting the package's mis-declaration.
 * `@svgr/plugin-jsx@8.1.0` ends in `module.exports = jsxPlugin` with no `__esModule` marker, so a
 * default import yields the function, but its `index.d.ts` declares `export { jsxPlugin as
 * default }`, which `nodenext` types as the module namespace. The cast is checked when the config
 * loads, so a release that moves to `exports.default` fails here, by name.
 */
function resolveSvgrJsxPlugin(): SvgrPlugin {
  if (typeof jsxPluginModule !== "function") {
    throw new TypeError(
      "`@svgr/plugin-jsx` no longer default-exports its plugin function, so the icon " +
        "compiler cannot pass it by value. Read the package's current export shape and " +
        "pass whatever it exports now — never the plugin's NAME, which `@svgr/core` " +
        "resolves with a bare require that only the installer's layout satisfies.",
    );
  }
  return jsxPluginModule as SvgrPlugin;
}

/** The emitter every face is compiled by, resolved once when the config loads. */
const SVGR_JSX_PLUGIN: SvgrPlugin = resolveSvgrJsxPlugin();

/** The collection name our own faces answer to: `~icons/signature/<name>`. */
const SIGNATURE_ICON_COLLECTION = "signature";

/** The Iconify package the borrowed icons are drawn from. */
const TABLER_ICON_PACKAGE = "@iconify-json/tabler";

/** The directory holding one `.svg` per signature face. */
const SIGNATURE_FACE_DIRECTORY = fileURLToPath(
  new URL("../src/renderer/src/assets/icons/signature", import.meta.url),
);

/** The attributes the app puts on each root, stripped off its descendants so they inherit. */
const DRAWN_PRESENTATION_ATTRIBUTE =
  /\s(?:fill|stroke|stroke-width|stroke-linecap|stroke-linejoin)="[^"]*"/g;

/**
 * The SVG with the drawing elements' presentation attributes removed. The root tag is kept
 * unchanged, because {@link strokeContractFor}'s answer lands there.
 */
function withoutDrawnPresentation(svg: string): string {
  const rootTagEnd = svg.indexOf(">");
  const rootTag = svg.slice(0, rootTagEnd + 1);
  const body = svg.slice(rootTagEnd + 1);
  return `${rootTag}${body.replace(DRAWN_PRESENTATION_ATTRIBUTE, "")}`;
}

/** One weight in CSS pixels for the two supported collections, regardless of view box. */
function strokeContractFor(collection: string, iconName: string): Record<string, string> {
  if (collection !== SIGNATURE_ICON_COLLECTION && collection !== "tabler") {
    throw new Error(`The app draws no icons from "${collection}" (asked for "${iconName}").`);
  }
  return {
    fill: "none",
    stroke: "currentColor",
    "stroke-width": String(GLYPH_STROKE_WIDTH),
    "stroke-linecap": "round",
    "stroke-linejoin": "round",
  };
}

/** A generated component's own identifier, which only a stack trace ever shows. */
function faceComponentName(collection: string, iconName: string): string {
  const words = `${collection}-${iconName}`.split(/[^A-Za-z0-9]+/u).filter((word) => word !== "");
  return words.map((word) => `${word.charAt(0).toUpperCase()}${word.slice(1)}`).join("");
}

/**
 * One loaded SVG compiled to a React component by `@svgr`. The imported plugin is passed as a
 * value, not by the string `compiler: "jsx"` uses, which `@svgr/core` resolves with a bare
 * `require`. That makes the dependency visible to the dead-code gate, which would report
 * `@svgr/plugin-jsx` unused when reached only through a string (the gate admits no
 * dependency exemption), and it stops resolution depending on pnpm's hoisted layout. `raw` was
 * rejected because it can only be rendered through `dangerouslySetInnerHTML`.
 *
 * `ref` and `titleProp` are left off: they add a `forwardRef` wrapper and a `title` prop with
 * `aria-labelledby` to every face, and `Glyph.tsx` uses neither, naming a glyph through
 * `aria-label`.
 */
async function compileFaceToReactComponent(
  svg: string,
  collection: string,
  iconName: string,
): Promise<string> {
  return svgToReactComponent(
    svg,
    { plugins: [SVGR_JSX_PLUGIN] },
    { componentName: faceComponentName(collection, iconName) },
  );
}

/**
 * The `~icons/*` resolver, compiled to React components at build time. It is called once per
 * consuming configuration: a Vite plugin instance belongs to the config that installs it, and
 * projects sharing one object would share whatever state it caches.
 */
export function iconCompilationPlugin(): Plugin | Plugin[] {
  return Icons({
    // `extension` makes the resolved specifier end in `.jsx`, so the bundler applies its JSX
    // transform to what comes back.
    compiler: { compiler: compileFaceToReactComponent, extension: "jsx" },
    customCollections: {
      ...ExternalPackageIconLoader(TABLER_ICON_PACKAGE),
      [SIGNATURE_ICON_COLLECTION]: FileSystemIconLoader(SIGNATURE_FACE_DIRECTORY),
    },
    transform: withoutDrawnPresentation,
    iconCustomizer: (collection, iconName, props) => {
      Object.assign(props, strokeContractFor(collection, iconName));
    },
  });
}
