import type {
  PreviewDeviceInput,
  PreviewScreencastElement,
} from "@ai-sidekicks/contracts/preview/methods";
import type { PreviewPicture } from "#shared/preview.js";
import type { DaemonStartCall } from "#renderer/hooks/useDaemonStartAction.js";

/** Only the press the page reported can supply a menu or authorize a later edit. */
export type PageMenu = Extract<PreviewScreencastElement, { kind: "menu" }>;

/** A single subscription, released with its visible viewport. */
export interface RemotePageSource {
  readonly restart: DaemonStartCall;
  watch(surface: PageSurface): () => void;
  type(): void;
  external(address: string | undefined): (() => void) | undefined;
  capture(zoom: number): Promise<PreviewPicture | undefined>;
}

/** Local picture and clipboard target. No page content is inserted as markup. */
export interface PageSurface {
  readonly canvas: HTMLCanvasElement;
  readonly field: HTMLTextAreaElement;
  connected(input: PageInput | undefined): void;
  report(detail: string): void;
  menu(menu: PageMenu | undefined): void;
}

/** A frame and all input derived from it belong to the same live stream. */
export interface PageInput {
  send(input: PreviewDeviceInput): void;
  dismiss(menu: PageMenu): void;
  copy(text: string, cut?: PageMenu): void;
  paste(menu?: PageMenu): void;
  selectAll(menu: PageMenu): void;
}
