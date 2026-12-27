import type {
  PreviewDeviceInput,
  PreviewFileChooserMode,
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
  external(open: () => Promise<void>): () => void;
  capture(zoom: number): Promise<PreviewPicture | undefined>;
}

/** Local picture and clipboard target. No page content is inserted as markup. */
export interface PageSurface {
  readonly canvas: HTMLCanvasElement;
  readonly field: HTMLTextAreaElement;
  machine(): string;
  hold(save: HeldFile | undefined): void;
  choose(picker: FilePress | undefined): void;
  connected(input: PageInput | undefined): void;
  report(detail: string | undefined, retry?: boolean): void;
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

/** A file awaiting the device's explicit decision after its original viewer left. */
export interface HeldFile {
  readonly name: string;
  respond(keep: boolean): void;
}

/** Remote latency can outlast the browser's permission to open a file picker. */
export interface FilePress {
  readonly mode: PreviewFileChooserMode;
  respond(pick: boolean): void;
}
