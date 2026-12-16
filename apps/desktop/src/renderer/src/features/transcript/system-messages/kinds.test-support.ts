import { providerSectionsFixture } from "#renderer/store/providers/sections.test-support.js";
import type { SystemMessageContext } from "./kinds.js";

/** The fixture provider list as a transcript without a bound agent reads it. */
export const fixtureMessageContext: SystemMessageContext = {
  providers: providerSectionsFixture(),
  agentId: undefined,
  places: undefined,
};
