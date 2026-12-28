// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The machine-wide browser methods behind Settings › Browser.

import { type CompiledSchemaCheck, SCHEMA_FORMATS } from "../../schema-check.js";
import type { SiteOrigin } from "../browser.js";

// prettier-ignore
const formats18 = SCHEMA_FORMATS["site-origin"];
/** Checks that a value is a {@link SiteOrigin}. */
// prettier-ignore
export const validateSiteOrigin: CompiledSchemaCheck<SiteOrigin> = /* @__PURE__ */ Object.assign(function (this: any, data: any, {instancePath="", parentData, parentDataProperty, rootData=data, dynamicAnchors={}}: any = {}): data is SiteOrigin {let vErrors: any = null;let errors: any = 0;const evaluated0: any = validateSiteOrigin.evaluated;if(evaluated0.dynamicProps){evaluated0.props = undefined;}if(evaluated0.dynamicItems){evaluated0.items = undefined;}if(errors === 0){if(errors === 0){if(typeof data === "string"){if(!(formats18(data))){validateSiteOrigin.errors = [{instancePath,schemaPath:"#/format",keyword:"format",params:{format: "site-origin"}}];return false;}}else {validateSiteOrigin.errors = [{instancePath,schemaPath:"#/type",keyword:"type",params:{type: "string"}}];return false;}}}validateSiteOrigin.errors = vErrors;return errors === 0;}, { evaluated: {"dynamicProps":false,"dynamicItems":false} as any });
