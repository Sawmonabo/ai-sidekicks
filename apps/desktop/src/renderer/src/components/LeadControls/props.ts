import type {
  AgentBindingSwitchPending,
  EffortToggleSelection,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { LastLeadModel } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderLeadReadResponse } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type {
  PermissionLevel,
  SessionMode,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type {
  ObservedProviderOption,
  ProviderOptionSetting,
} from "@ai-sidekicks/contracts/provider/declaration";
import type { EffortHistory } from "#renderer/lib/provider-binding/effort.js";
import type { DriverCatalogReading } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { LeadMenuBinding } from "./useLeadMenus.js";

/** The lead read and its current session or draft actions. */
export interface LeadControlsProps {
  readonly pending?: AgentBindingSwitchPending | undefined;
  readonly history: EffortHistory;
  readonly onToggle:
    | ((choice: EffortToggleSelection, level: string, target?: ModelTarget) => SelectionResult)
    | undefined;
  readonly onModel: (model: ModelTarget, isCurrent: boolean) => SelectionResult;
  readonly onEffort: ((level: string) => SelectionResult) | undefined;
  readonly onSpeed: ((speed: string) => void) | undefined;
  readonly onClearSpeed?: (() => void) | undefined;
  readonly onMode: (mode: SessionMode) => SelectionResult;
  readonly onPermission: (level: PermissionLevel) => SelectionResult;
  readonly outputSpeed: string | undefined;
  readonly outputSpeedName?: string | undefined;
  readonly options?: {
    readonly observed: readonly ObservedProviderOption[];
    readonly choose: (setting: ProviderOptionSetting) => SelectionResult;
  };
  readonly isDraft: boolean;
  readonly isSessionModel?: boolean | undefined;
  readonly modelMenu?: LeadMenuBinding;
  readonly isLevelWaiting?: boolean | undefined;
  readonly provider: ProviderId | undefined;
  readonly model: ProviderModel | undefined;
  readonly modelId: string | undefined;
  readonly largerWindow: number | undefined;
  readonly effort: string | null;
  readonly permissionLevel: PermissionLevel | undefined;
  readonly sessionMode: SessionMode | undefined;
  readonly resolved: ProviderLeadReadResponse | undefined;
  readonly catalog: DriverCatalogReading | undefined;
  readonly sectionOf: (provider: ProviderId) => ProviderSection;
  readonly hasFailed: boolean;
  readonly disabled: boolean;
  readonly retryCatalog: (() => void) | undefined;
  readonly manageProviders: (provider?: ProviderId) => void;
}

type ModelTarget = Omit<LastLeadModel, "effort">;
type SelectionResult = void | Promise<boolean>;
