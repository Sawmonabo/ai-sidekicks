# Page-Host Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Page-Host Method Registry

The Preview pane and the machine-wide Browser page are served by two daemon JSON-RPC roots, `preview` and `browser`. Both register against the Plan-005 `MethodRegistry` in that plan's remainder, which owns them along with the daemon-side pieces they answer from ([Plan-005 CP-005-10](../../plans/005-local-ipc-and-daemon-control.md#cp-005-10--the-daemons-page-host-namespaces-preview-and-browser-owed-to-plan-020-cp-020-5)).

**Why the daemon and not the main process.** There are TWO page hosts and ONE endpoint: the desktop's own native page view, and — where no desktop runs — the daemon's headless browser, driven over the service's own CDP transport (`chromiumoxide_cdp` types) on a pipe with no listening port, every session's pages living in the profile's default context and every page getting `Emulation.setFocusEmulationEnabled` and `Page.setInterceptFileChooserDialog {enabled: true}` at creation, so the service's own debugger session takes a page's saves and its file choosers. One resolver in the daemon returns the live host and nothing above it branches, so an agent never knows which host it is talking to: the daemon reaches the desktop's pages through the relay's debugger link on the connection the app dials to the service, never a debug port, and the headless browser directly. Putting the verbs on the daemon is what makes that true; putting them on the main process would give the no-desktop case no surface at all. A file a page saves, in the Preview pane of the machine's own desktop window, opens the system save dialog: the Preview feature asks for it through the platform bridge, and the main process owns the dialog and the file write, so the window gains no file access. A download or a picker call belongs to the source of the last input that reached its page — the person at the machine, a device, an agent's browser call or a workflow step — until another source's input reaches the page, with no timer, so a download a slow server starts still goes to the device that pressed; a press at the machine that reaches the page while a relayed command awaits its reply leaves it to no one. A save a device owns goes to that device on both hosts, and a write the page finishes through a picker's handle goes to the device that picked it: the service stages the file in the session's folder under `~/.ai-sidekicks/preview-staging/`, named and cleaned by the service — on the desktop host main's `will-download` handler calls `item.setSavePath` with a path main mints in that folder, which it reads once per connection (`preview.page.stagingFolder.read`), and reports the item in every end state (`preview.page.download.report`); on the headless host the service's own browser session sets `Browser.setDownloadBehavior` on the default context (`allowAndName`, `downloadPath` the staging root shared by every session's pages, `eventsEnabled: true`; Chromium sanitizes the suggested name, `../../escape name.bin` → `_.._escape name.bin`, and the service stages under that name), attributes each download to its session by `Browser.downloadWillBegin`'s `frameId`, reads `Browser.downloadProgress` (`state` `completed` carries `filePath`) and moves the finished `<guid>` file into the session's staging folder, so the file lands once — and sends it on that device's stream as a `save` element and `savePart` parts of at most 256 KiB, with no cap on its size, which the device saves as its own host saves a file and acknowledges (`preview.screencast.save.acknowledge`); a device with no live stream gets it, whole, when it opens Preview on the session again. A save no person started, an agent's own click or a workflow step, is kept: the service moves the file main reports for it, or the finished headless download, into the session's browser-output folder on the host the browser runs on, and names its path in the tool result, so no agent download is refused. The staging folder is always the service's to read, on every computer: for a session in a WSL 2 distribution the service carries the session's files between its staging folder on Windows and the distribution through that distribution's WSL server ([ADR-039](../../decisions/039-sessions-in-wsl-2-distributions.md)). A file chooser a page opens from another device's press is that device's, on both hosts: the service, which intercepts choosers on its own debugger session (`Page.setInterceptFileChooserDialog`, `Page.fileChooserOpened`), on the desktop only while a device's input or an agent's browser call owns the page, sends it on the device's stream, the device picks one of its own files and stages it on the machine through the attachment ingest ([Spec-012 §Ingest Validation And Payload Bounds (V1)](../../specs/012-artifacts-files-and-attachments.md#ingest-validation-and-payload-bounds-v1)), and the service sets it on the input with `DOM.setFileInputFiles`, so the page sees its `input` and `change` events; a chooser with no `backendNodeId`, which the protocol sends only for one not opened by an `<input type="file">`, is a page's own `showOpenFilePicker`, `showSaveFilePicker` or `showDirectoryPicker`, which interception itself refuses with an `AbortError` ("Intercepted by Page.setInterceptFileChooserDialog()", [`global_file_system_access.cc`](https://chromium.googlesource.com/chromium/src/+/main/third_party/blink/renderer/modules/file_system_access/global_file_system_access.cc)), so the device is sent nothing for that event; instead a wrapper the service adds to every page and every worker it starts, ahead of any of their own script, replaces those three pickers, keeping the browser's own rule that a picker opens only while a press's activation lasts (`navigator.userActivation.isActive`, 5 s in Chromium and Firefox) and otherwise throws a `SecurityError`: for a device's press an open or folder picker reaches the device as a file chooser, the files it picks are staged and dropped on the page with a tagged `Input.dispatchDragEvent` that only the wrapper claims, and `getAsFileSystemHandle()` gives the page real handles, while a save picker gets an empty staged file named its `suggestedName`, cleaned, and each write the page finishes through any of those handles, in any of its realms, goes to the device that picked it as any save does, an edit in place to an opened file included, the newest finished write replacing one still waiting; a press at the machine itself opens the system dialog, and on the desktop the relay answers the agent browser tools' `Page.setInterceptFileChooserDialog` itself, so the agent's connection never takes that dialog away ([Page](https://chromedevtools.github.io/devtools-protocol/tot/Page/), [DOM](https://chromedevtools.github.io/devtools-protocol/tot/DOM/)). The renderer owns no page: it publishes the rectangle a page is positioned to and renders the outcomes, through the preload bridge's own page-host namespace — a **bridge namespace canonical in the `PlatformBridge` interface in the front end's `services/platform/`** per the api-payload-contracts.md §Source-of-Truth Policy, which shares the word `browser` with the root below and is a different surface: the bridge positions and captures a page, the root below manages pages and site data. The bridge's `daemon`, `native` and `window` namespaces are canonical in that same file and are not mirrored here; what the design fixes about them is one rule each — every address the console hands outward goes through the bridge's external-open except a loopback address printed in a reply, a tool row or a shell, which opens in the Preview pane instead; the composer's attach picker takes files only and several at a time, never a folder, and hands back tokens, never a path; and any side pane can move into its own window.

| Method | Procedure type | Request → Response | What it carries |
| --- | --- | --- | --- |
| `preview.page.subscribe` | `subscription` | `PreviewPageSubscribeRequest` → `PreviewPageListFrame` (stream) | The session's open pages in the session's order — address, title, favicon, load state, history depth, zoom, and whether the page is released — plus the active index; read by the renderer and by the main process, which keeps one page view per page in step with it |
| `preview.page.open` | `mutation` | `PreviewPageOpenRequest` → `PreviewPageOpenResponse` | Opens a page from an address or from a discovered dev server; the main process also calls it with the address of a popup a page opens, so a popup becomes a page and never a window. Where the page needs the headless browser and it cannot start, refused with `preview.browser.cannotStart`, whose details are the `BrowserChromiumCannotStart` reading |
| `preview.page.close` | `mutation` | `PreviewPageRequest` → `PreviewPageCloseResponse` | Closes one page |
| `preview.page.activate` | `mutation` | `PreviewPageRequest` → `PreviewPageActivateResponse` | Makes one page the open one; refused with `preview.browser.cannotStart` as `preview.page.open` is |
| `preview.page.reorder` | `mutation` | `PreviewPageReorderRequest` → `PreviewPageReorderResponse` | Moves one page to a new place in the strip; the order is the session's, so every device draws it the same |
| `preview.page.navigate` | `mutation` | `PreviewPageNavigateRequest` → `PreviewPageNavigateResponse` | Navigates a page; back, forward and reload ride the same verb rather than three of their own; refused with `preview.browser.cannotStart` as `preview.page.open` is |
| `preview.page.zoom.update` | `mutation` | `PreviewPageZoomUpdateRequest` → `PreviewPageZoomUpdateResponse` | Sets a page's zoom factor on the executing machine: main's `webContents.setZoomFactor` on the desktop host, and on the headless host one `Emulation.setDeviceMetricsOverride` of the service's own, the page's size divided by the factor and its device scale times it, sent again after any browser call that resizes the page and after a debugger client detaches |
| `preview.devServer.subscribe` | `subscription` | `PreviewDevServerSubscribeRequest` → `PreviewDevServer[]` (stream) | The dev servers discovered for the session — each server whose process's working folder is inside the session's project folder, and any this session started through its process tree — with name, framework where known, port. Ticks only while a project session is live or a shared-ports reader follows a non-empty list |
| `preview.mark.snapshot` | `mutation` | `PreviewMarkSnapshotRequest` → `PreviewMarkSnapshotResponse` | Holds hit targets for the pictured document and viewport. A changed view during capture gives `preview.mark.snapshotNotHeld`. Changes after opening leave the sheet editable |
| `preview.mark.send` | `mutation` | `PreviewMarkSendRequest` → `PreviewMarkSendResponse` | The frozen picture and its marks, naming the snapshot they are resolved against, staged as one attachment in the session's composer; it goes to the provider with the ordinary Send. A snapshot the daemon no longer holds is refused with `preview.mark.snapshotNotHeld` |
| `preview.screencast.subscribe` | `subscription` | `PreviewScreencastSubscribeRequest` → `PreviewScreencastElement` (stream) | The page's live picture for another device: its frames; the page's right-click menu — its point, in frame pixels, the link under the press, whether it landed in a field that takes text, whether the page allows a cut and a copy there, and the selected text, none where it allows no copy, as in a password field, sent when the page leaves a device's menu uncanceled; a file chooser or a File System Access picker a device's press or key opened; a file the page saved for that device, a download its press or key started or a write finished through its picker's handle, as a `save` element followed by its `savePart` parts, one save at a time, a save held while the device had no stream sent whole once it opens Preview on the session again; and `saveCanceled` for a save the machine's low disk canceled. Another device only, live only while that device has the pane open. With no `sessionId` it is the sign-in page's live picture, for a device with no desktop, addressed by the page alone, since that page belongs to no session; the session-scoped methods below also omit `sessionId` for that page. A page that is neither the named session's nor, with no session, the sign-in page is refused with `preview.page.notFound` wherever that scope is required |
| `preview.screencast.acknowledge` | `mutation` | `PreviewScreencastAcknowledgeRequest` → `EmptyPayload` | Acknowledges one frame by its `ackToken`, which the service passes to `Page.screencastFrameAck` |
| `preview.screencast.input.send` | `mutation` | `PreviewScreencastInputSendRequest` → `PreviewScreencastInputSendResponse` | One press, move, release, wheel, touch or key from the device, answered with the `messageId` the service gives it, which a menu, a file chooser or a download that input raised names |
| `preview.screencast.edit` | `mutation` | `PreviewScreencastEditRequest` → `PreviewMenuEditResponse` | The device's menu's `Paste` with its text, `Select all`, or `Cut`'s removal, naming the menu's `messageId`; refused with `preview.editRefused`, changing nothing, where the page took other input after the menu opened |
| `preview.screencast.fileStage.start` | `mutation` | `PreviewScreencastFileStageStartRequest` → `ArtifactIngestStartResponse` | Reserve a temporary file only for this device’s open sign-in chooser. Repeating the same opening returns the original handle |
| `preview.screencast.fileStage.write` | `mutation` | `ArtifactIngestWriteRequest` → `ArtifactIngestWriteResponse` | One chunk under the same limits and numbering as attachment ingest, bound to the same viewer and chooser |
| `preview.screencast.fileStage.complete` | `mutation` | `ArtifactIngestCompleteRequest` → `PreviewScreencastFileStageCompleteResponse` | Return a temporary file reference redeemable only on that chooser. An empty chooser answer or a disconnect discards remaining staged uploads |
| `preview.screencast.save.read` | `mutation` | `PreviewScreencastSaveReadRequest` → `EmptyPayload` | A browser grants its stream one `savePart` at the next byte. A receiving desktop takes parts automatically under lane credit |
| `preview.screencast.file.choose` | `mutation` | `PreviewScreencastFileChooseRequest` → `PreviewScreencastFileChooseResponse` | The device's answer to a file chooser or a File System Access picker its press or key opened: the files it picked from its own, each first staged on the machine through the `artifact.ingest.start` / `artifact.ingest.write` / `artifact.ingest.complete` trio (the `fileStage` trio for sign-in pages) and named here by its artifact id, a folder's each with its path inside the folder, which the service sets on the page's input or drops on the page for its picker, or none for a cancel; a malformed path is refused with `preview.filePathRefused` |
| `preview.screencast.save.acknowledge` | `mutation` | `PreviewScreencastSaveAcknowledgeRequest` → `EmptyPayload` | The device has written a save's last part where its host keeps it, or thrown a held save away with `Cancel`, so the service deletes its copy and starts that device's next save |
| `browser.siteData.list` | `query` | `EmptyPayload` → `BrowserSiteDataListResponse` | The sites with saved data, each saying whether it holds an unexpired cookie |
| `browser.siteData.forget` | `mutation` | `BrowserSiteRequest` → `BrowserSiteDataForgetResponse` | `Forget`: one site's full erase — cookies, storage, cache and service workers — across its registrable domain |
| `browser.siteData.clear` | `mutation` | `EmptyPayload` → `BrowserSiteDataClearResponse` | Clears every site's saved data |
| `browser.cookie.clear` | `mutation` | `BrowserSiteRequest` → `BrowserCookieClearResponse` | `Clear cookies`: one site's cookies across its registrable domain, parent-domain cookies included, and nothing else |
| `browser.site.signIn` | `mutation` | `BrowserSiteRequest` → `BrowserSiteSignInResponse` | `Sign in`: opens the site in a browser page of its own that belongs to no session, over the machine's one site-data set, showing the address line and nothing else: where a desktop is open, in main's partition (`preview.signInPage.open`), shown locally for a local caller and streamed for a linked viewer, and otherwise on the headless host, which a device watches through `preview.screencast.subscribe` with no `sessionId`. Refused with `preview.browser.cannotStart` where it needs the headless browser and that cannot start; a fetch it starts shows in `browser.chromium.read`'s `fetchingVersion` |
| `preview.signInPage.close` | `mutation` | `PreviewSignInPageCloseRequest` → `PreviewPageCloseResponse` | Closes the sign-in page: called by a device, and by main when the sign-in window closes; the daemon ends that page's live picture, and the Browser page reads `browser.siteData.list` again. Closing a page that is already gone answers the same, as every close does |
| `browser.chromium.read` | `query` | `EmptyPayload` → `BrowserChromiumReadResponse` | Which browser the headless host uses — an installed Chrome or Edge, or Chrome for Testing's headless shell — with its version and when it was fetched, why it cannot start here, where it cannot, and the version a fetch is fetching now, whoever started it, a sign-in included |
| `browser.chromium.fetch` | `mutation` | `EmptyPayload` → `BrowserChromiumFetchResponse` | `Fetch it again`: fetches Chrome for Testing's headless shell again; its progress is the fetch's own flow row. The fetch a session's browser call starts on first need shows as that session's `session.notice.posted` of kind `chromiumFetching {sessionId, version}`, one flow row, before the call goes on |

**The main process's page host.** The desktop's pages live in the main process, so the daemon also calls the main process, and the main process reports to the daemon, on the `preview` root. These calls ride the client helper's connection to the service, which the app labels with `ConnectionInitializeRequest.clientId` — a label, not authentication — and never the preload bridge or a port. A connection becomes the page host by its `preview.page.stagingFolder.read` or its first `preview.page.target.report`, and a second connection asking to be the page host while one holds the role is refused with `preview.pageHost.alreadyHeld`; on a signed build a connection its handshake did not admit by the desktop client's signature is refused with `auth.callerRefused`. Main's orderly quit calls `preview.page.siteData.carry` and waits on it, for a bounded time, before its connection closes; the daemon reads main's cookies and storage through the cookie calls and the storage script before it answers, so a login made on the desktop reaches the background browser, and a crash carries nothing. Main's per-event reports (`preview.page.target.report`, `.debugger.report`, `.menu.report`, `.localInput.report` and `.size.report`) take no call slot and are not marked mutating in the method registry, so a burst of them neither meets `connection.call.limitReached` nor records in-flight mutations; a browser reply past the 7 MiB message cap ([Spec-006 §Wire Format](../../specs/006-local-ipc-and-daemon-control.md#wire-format)) fails that one call, never the link.

| Method | Direction | Procedure type | Request → Response | What it carries |
| --- | --- | --- | --- | --- |
| `preview.page.target.report` | main → daemon | `mutation` | `PreviewPageTargetReportRequest` → `PreviewReceivedResponse` | A view registers its debug target, including a sign-in page. Later reports carrying `visibility` update only that connection's matching target in increasing revision order. The first registration makes the connection the page host, refused with `preview.pageHost.alreadyHeld` while another holds the role, and with `auth.callerRefused` on a signed build from a connection not admitted by signature |
| `preview.page.chromium.read` | daemon → main | `query` | `{}` → `InstalledChromiumReading` | The embedded Chromium version, including when no views are open |
| `preview.page.view.open` | daemon → main | `mutation` | `PreviewPageRequest` → `PreviewPageTargetReportRequest` | Creates or rejoins a native view for a page id and reports its own debug target |
| `preview.page.view.close` | daemon → main | `mutation` | `PreviewPageViewCloseRequest` → `PreviewPageViewCloseResponse` | Closes the native view and debugger. For idle or low-memory release, `ifHidden` pins the exact target and visibility revision. Main answers `closed: false` if the view changed or became visible. The tab and its address survive release. |
| `preview.page.debugger.send` | daemon → main | `mutation` | `PreviewPageDebuggerMessageRequest` → `PreviewReceivedResponse` | One debug-protocol command to a page, which main passes to that page view's in-process debugger |
| `preview.page.debugger.report` | main → daemon | `mutation` | `PreviewPageDebuggerMessageRequest` → `PreviewReceivedResponse` | One debug-protocol reply or event from a page view; main carries no `Page.fileChooserOpened` where a press or key at the machine reached that page while the relayed command it followed awaited its reply, so that chooser reaches no one |
| `preview.page.menu.report` | main → daemon | `mutation` | `PreviewPageMenuReportRequest` → `PreviewReceivedResponse` | The right-click menu a press main relayed raised, for which main pops no menu, and none where another press at that moment could have raised the same menu: the relayed message's id, the menu's point, its frame's address, the link under the press, whether the press landed in a field that takes text, whether the page allows a cut, a copy and select all there, and the selected text, left out where it allows no copy; the service hands it to the device whose press it was and drops it for an agent's |
| `preview.page.stagingFolder.read` | main → daemon | `query` | `EmptyPayload` → `PreviewPageStagingFolderReadResponse` | The folder main writes a relayed download into, read once per connection; the read makes the connection the page host, refused with `preview.pageHost.alreadyHeld` while another holds the role, and with `auth.callerRefused` on a signed build from a connection not admitted by signature |
| `preview.page.localInput.report` | main → daemon | `mutation` | `PreviewPageLocalInputReportRequest` → `PreviewReceivedResponse` | A press or key at the machine reached the page, sent once after each relayed input to it, so the page's next download or picker call is the person's at the machine |
| `preview.page.size.report` | main → daemon | `mutation` | `PreviewPageSizeReportRequest` → `PreviewReceivedResponse` | Main started or stopped holding an agent's size for a page — `Fill pane`, the session's end — so the relay refuses the scroll and pinch gestures only while a size is held |
| `preview.page.siteData.carry` | main → daemon | `mutation` | `EmptyPayload` → `PreviewPageSiteDataCarryResponse` | Main's orderly quit, which waits on the answer for a bounded time: the daemon reads main's cookies and storage before it answers, so the background browser takes over with the desktop's logins |
| `preview.page.download.report` | main → daemon | `mutation` | `PreviewPageDownloadReportRequest` → `PreviewPageDownloadReportResponse` | A download a relayed input owns, which main's `will-download` handler wrote under an id it minted, reported as `started` while paused, then in its end state, `completed`, `cancelled` or `interrupted`, or `lowDiskSpace` where main canceled it because it would leave under `PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES` (2 GiB) free on the staging folder's volume, which the service turns into the owning device's `saveCanceled`, with the last relayed input main carried to the page unless a local press overlapped it. The service sends a completed one to the device that owns it, or holds it, keeps a completed one an agent's or a workflow step's input owns, or none does, in the session's browser-output folder, and refuses and deletes one that did not complete |
| `preview.save.read` | main → its own daemon | `query` | `PreviewSaveReadRequest` → `PreviewSaveReadResponse` | A desktop app reaching another machine: one part of a save its own service kept for it, which main writes to the path the system save dialog chose |
| `preview.page.edit` | daemon → main | `mutation` | `PreviewPageEditRequest` → `PreviewMenuEditResponse` | A device's `Paste` with its text, `Select all`, or `Cut`'s removal from that menu, naming the menu by its message id, which main answers with `webContents.insertText(text)`, `selectAll()` or `delete()` in the frame holding focus while that menu is still the page's current one, and otherwise refuses with `preview.editRefused`, changing nothing; the service hands that refusal back to the device as `preview.screencast.edit`'s |
| `preview.page.cookie.list` | daemon → main | `query` | `PreviewPageCookieListRequest` → `PreviewPageCookieListResponse` | The desktop host's cookies, each a `PreviewCookie`, when the headless host takes over |
| `preview.page.cookie.update` | daemon → main | `mutation` | `PreviewPageCookieUpdateRequest` → `PreviewPageCookieUpdateResponse` | Cookies written into the desktop host when it takes over, `expires` mapped to Electron's `expirationDate` |
| `preview.page.cookie.clear` | daemon → main | `mutation` | `PreviewPageCookieClearRequest` → `PreviewClearedResponse` | One site's cookies cleared across its registrable domain, answered with Electron's `ses.clearData` given `dataTypes: ['cookies']`, the one call that removes a parent-domain cookie |
| `preview.page.siteData.clear` | daemon → main | `mutation` | `PreviewPageSiteDataClearRequest` → `PreviewClearedResponse` | One site's saved data or, with no origins, every site's, answered with `ses.clearData({origins, dataTypes})` for named sites and `ses.clearData()` for all |
| `preview.signInPage.open` | daemon → main | `mutation` | `PreviewSignInPageOpenRequest` → `PreviewReceivedResponse` | `browser.site.signIn` on a machine whose desktop is open: main uses the same partition for linked viewers and opens a local window with only the address line for a local sign-in, under the page id the daemon minted, and reports its target as any page's |

**The menu trigger set.** Which inputs raise a page's menu is declared once in the contracts, keyed by operating system (`PreviewMenuTriggerSet::of` in `crates/sidekicks-contracts/src/preview/page_host.rs`, generated as `PREVIEW_MENU_TRIGGER_SETS`), as Chromium reads them there: the right button at its press on macOS and Linux and at its release on Windows; a left press with Control on macOS only; the context-menu key alone at its press on macOS and Linux and at its release on Windows; and Shift+F10 at its press on Linux and Windows. Main marks each trigger it relays by that set, and the headless host numbers each trigger a device sends by it.

The main process attaches Electron's in-process debugger to each Preview page view and to no other `webContents`. The relay joins those pages into one browser whose target list is exactly the Preview pages, the console's own windows absent; on a page's session it answers every `Target.*` command from its own target list, scoped to that session's own targets (the page, and the frames and workers attached under it) and never another session's, and refuses every `Browser.*` command, because a page's debugger reaches every target in the app. On the headless host the daemon does the same on its own CDP session. For `Clear cookies`: `Storage.getCookies`, then `Storage.setCookies` with `expires: 0` for each cookie whose domain falls in the row's registrable domain (`psl`). For `Forget`: that plus `Storage.clearDataForOrigin {origin, storageTypes: "all"}` for each origin the row lists. Moving site data between the two hosts happens only when one takes over from the other: cookies through the cookie calls, local storage and IndexedDB copied by script, and passkeys never crossing, which the pane says rather than silently dropping a login.

**The agent's browser tools are not session verbs.** They are tools of the daemon's shared `sidekicks` tool server, attached to the calling session's debug endpoint and reached by the provider through that session's one entry for the server. The renderer learns about them the way it learns about any tool call — as rows in the transcript — so no verb above dispatches one. `Browser tools for sidekicks`, a switch in the machine's settings file, decides whether the browser tools are in that entry's tool list: off leaves only them out, and the entry stays for the daemon's other tools. `Remember site data`, the other browser switch, is the settings file's too; neither is a verb. Off follows Chrome's model: the set in use keeps working while the browser is open and is erased when it closes, so a login does not survive a restart — on the desktop a partition without `persist:`, which Electron keeps in memory ([Electron: session.fromPartition](https://github.com/electron/electron/blob/main/docs/api/session.md)), and on the headless host a temporary profile folder the service creates and removes after `Browser.close`, the saved set erased at that close; the headless browser closes after ten idle minutes, so a login there can end then.

```ts
// One open page in a session's Preview pane. The id is the daemon's; no client mints one.
interface PreviewPage {
  pageId: string;
  address: string;
  devServerPort?: number; // the original port when this page follows a dev server
  host: string;
  title: string; // show host while the title is empty
  // The page's own image, if available. All icons together share the frame's 4 MiB attachment cap.
  favicon: { mediaType: string; data: Uint8Array } | null;
  loadState: { kind: "loading"; progress: number | null } | { kind: "loaded" } | { kind: "failed" };
  // The history depth behind and ahead of where the page stands — what the back and forward controls
  // read to decide whether they can act. They are the one pair of controls the console grays in place
  // rather than hiding, because the person changes their subject by following a link.
  backDepth: number;
  forwardDepth: number;
  zoomFactor: number; // 1 when a page opens
  // A released page keeps its address, order and zoom and reloads when shown; the main process destroys
  // its page view. A page nobody has looked at for ten minutes is released, and when the machine's memory
  // falls below the workflow memory gate's headroom — 20% of physical memory, and at least 1 GiB — the
  // oldest page nobody is looking at is released first, one every 1.5 s until the reading is back above
  // it, never the page on screen.
  released: boolean;
}
interface PreviewPageSubscribeRequest {
  sessionId: SessionId;
}
// One emission of the stream: the first is the current state, then one per change. The daemon keeps each
// session's pages, including address, order, selection, zoom and icons, in its page store. A service
// restart reconnects the page views the app still holds without reloading them, and headless pages, and
// every page after an app restart, come back released.
interface PreviewPageListFrame {
  pages: PreviewPage[]; // in the session's order
  // The page the pane is showing. -1 where the session has no page open, so an empty pane is
  // representable without an optional member that a reader could mistake for "unknown".
  activeIndex: number;
}

// Opening is EITHER an address the person entered or a server the daemon discovered — a closed union,
// so a caller cannot ask for both and leave the daemon to choose. An entry the pane will not take is
// refused by NAMING THE CAUSE and the page stays where it was: text that is not an address is refused
// as not-an-address rather than searched, and a scheme the pane cannot open says so. An address carrying
// a username or a password opens as typed. Nothing is ever searched on the web.
type PreviewPageTarget = { kind: "address"; address: string } | { kind: "devServer"; port: number };
interface PreviewPageOpenRequest {
  sessionId: SessionId;
  target: PreviewPageTarget;
}
interface PreviewPageOpenResponse {
  pageId: string;
  // The page the ceiling released to make room, where one was released. Its address is kept and it
  // reloads on demand, so this is a fact the pane may report and never a refusal.
  releasedPageId?: string;
}

// The page `preview.page.close` and `preview.page.activate` act on.
interface PreviewPageRequest {
  sessionId: SessionId;
  pageId: string;
}
interface PreviewPageCloseResponse {
  closed: true;
}

interface PreviewPageActivateResponse {
  activePageId: string;
}

// The order is the session's, so every device draws the same strip.
interface PreviewPageReorderRequest {
  sessionId: SessionId;
  pageId: string;
  toIndex: number; // the place in the list without that page
}
interface PreviewPageReorderResponse {
  pageIds: string[]; // the session's new order
}

// One verb for five acts, because all five move the same page's position in its own history.
interface PreviewPageNavigateRequest {
  sessionId: SessionId;
  pageId: string;
  to:
    | { kind: "address"; address: string }
    | { kind: "back" }
    | { kind: "forward" }
    | { kind: "reload" };
}
interface PreviewPageNavigateResponse {
  pageId: string;
  address: string;
  backDepth: number;
  forwardDepth: number;
}

interface PreviewPageZoomUpdateRequest {
  sessionId: SessionId;
  pageId: string;
  zoomFactor: number;
}
interface PreviewPageZoomUpdateResponse {
  pageId: string;
  zoomFactor: number;
}

// Discovery is the DAEMON'S, never the renderer's: one probe loop per daemon, enumerating the
// machine's listening sockets, keeping each server whose process's working folder is inside the
// session's project folder, ones this session did not start included, plus any this session started
// through its process tree, never every local server, and probing each briefly. `startedHere` is
// read from the session's own process tree, so a server another session left running carries no
// mark. `name` and `framework` are `null` where the daemon could not tell, so the row reads the
// port alone; `null` means the server did not say rather than that it has none.
interface PreviewDevServerSubscribeRequest {
  sessionId: SessionId;
}
interface PreviewDevServer {
  port: number;
  name: string | null;
  framework: string | null;
  startedHere: boolean; // this session started the server, by its agent or in its own shell
}

// A mark drawn on the frozen picture. Three kinds: a numbered comment, a numbered box, and a pen
// stroke, which is never numbered — which is why removing a comment renumbers the comments and
// boxes and leaves strokes alone. A mark carries no element of its own: the send names the
// generation of the page snapshot the pane asked for when it froze the picture
// (`preview.mark.snapshot`), and the daemon, which holds that snapshot, finds each mark's element
// reference and box in it at send, so a mark drawn on another device's live picture reaches the
// agent as the same attachment as one drawn on the machine that runs the session. A comment lands
// on the smallest snapshot box holding its point, a box on the smallest holding its whole
// rectangle, else on the one it overlaps most; an element under an overlay is not told apart. A
// reference is valid ONLY for the snapshot generation that minted it, which is why the send names
// its generation, refused with `preview.mark.snapshotNotHeld` once the daemon no longer holds it.
// Page coordinates are viewport CSS pixels. A comment and a box are numbered and carry the
// person's note, `null` where they wrote none; a stroke is never numbered and carries its color,
// taken from the hue slider when it was drawn, while comments and boxes take the accent.
type PreviewMark =
  | { kind: "comment"; number: number; note: string | null; point: { x: number; y: number } }
  | {
      kind: "box";
      number: number;
      note: string | null;
      rect: { x: number; y: number; width: number; height: number };
    }
  | { kind: "stroke"; points: Array<{ x: number; y: number }>; color: string };
// The desktop reads the main frame loader before capture. Another device returns
// the generation of the frame it drew. A same-address reload changes both.
interface PreviewMarkSnapshotRequest {
  sessionId: SessionId;
  pageId: string;
  source: { kind: "desktop"; loaderId: string } | { kind: "screencast"; viewGeneration: number };
  // Scroll origin and visible size, in page CSS pixels.
  viewport: { x: number; y: number; width: number; height: number };
}
// The daemon keeps one set of hit targets per page while its picture remains editable.
// A newer generation, page closure, attachment removal or ordinary Send releases that set.
interface PreviewMarkSnapshotResponse {
  address: string; // committed address at capture, including any redirect
  snapshotGeneration: number;
}
// `Send marks` stages ONE attachment in the session's composer — the picture with the marks plus, per
// mark, its number, note, element reference and box (a stroke: its points and color), the page's address
// and its width — and focuses the draft. The attachment goes to the provider with the ordinary Send, in
// that provider's own image shape, and shows in the transcript as the user turn's picture.
interface PreviewMarkSendRequest {
  sessionId: SessionId;
  pageId: string;
  // The frozen picture the marks were drawn on — the page capture on the machine, the screencast frame on
  // another device — carried as a `Bytes` attachment beside the JSON, at most the frame's 4 MiB attachment cap. It
  // is never captured again at send, which would not match the marks.
  image: Uint8Array;
  address: string;
  width: number; // the page's width in CSS pixels when it was frozen
  snapshotGeneration: number; // the snapshot `preview.mark.snapshot` took when the picture froze
  // The marks that exist NOW, not the set at the moment the send control was pressed, so an attachment
  // whose last mark was removed sends nothing and goes away instead.
  marks: PreviewMark[];
}
// Editing the same generation replaces its previous staged artifact in place. The caller
// uses the returned artifact id for subsequent removal or ordinary Send. The count on the chip
// includes strokes. Removing the final mark uses session.attachment.remove.
interface PreviewMarkSendResponse {
  staged: SessionAttachmentSummary; // the composer's attachment chip, `<N> marks on <path>`
}

// `sessionId` is absent for the sign-in page, which belongs to no session, so a device with no
// desktop watches it by its page alone; the other page-scoped screencast methods below take the same optional
// `sessionId`, absent for that page.
interface PreviewScreencastSubscribeRequest {
  // Opening pane dimensions in physical pixels, each 1 to PREVIEW_SCREENCAST_MAX_EDGE (4096).
  // Viewers fit the shared picture locally on resize. The service reads a new size at reopen.
  maxWidth: number;
  maxHeight: number;
  sessionId?: SessionId;
  pageId: string;
}
// The sign-in page to close, `browser.site.signIn`'s.
interface PreviewSignInPageCloseRequest {
  pageId: string;
}
// Each frame carries what maps its pixels back to page coordinates, which is what lets a mark drawn on
// the picture carry the same element reference as one drawn on the page. Every frame is acknowledged:
// an unacknowledged stream stalls after a small fixed number of frames in flight, so acknowledgment is
// part of the contract rather than an optimization. A subscription runs one way, so the
// acknowledgments, the input, the menu's edits, the answer to a file chooser or a picker and the
// acknowledgment of a saved file come back as the methods below it: another device's touches
// reach the page as touch events with touch emulation left off, a pinch zooms only the picture on the
// device, and typed keys reach the page as key input.
interface PreviewScreencastFrame {
  pageId: string;
  imageData: Uint8Array; // a `Bytes` attachment beside the JSON, at most the frame's 4 MiB attachment cap
  metadata: {
    viewGeneration: number; // document and viewport at capture
    offsetTop: number;
    pageScaleFactor: number;
    deviceWidth: number;
    deviceHeight: number;
    scrollOffsetX: number;
    scrollOffsetY: number;
  };
  // The token the subscriber returns to acknowledge this frame.
  ackToken: string;
}
// One element of the stream. A menu, a file chooser and a download name the `messageId` of the device's
// input that raised them, so the device knows which of its presses each answers.
type PreviewScreencastElement =
  | ({ kind: "frame" } & PreviewScreencastFrame)
  | {
      kind: "menu";
      pageId: string;
      messageId: string;
      point: { x: number; y: number }; // frame pixels
      linkUrl?: string;
      isEditable: boolean; // a field that takes text, neither read-only nor disabled
      canCut: boolean;
      canCopy: boolean;
      selectionText?: string; // absent where the page allows no copy, as in a password field
    }
  | {
      // A file chooser or a File System Access picker a device's press or key opened; the device opens
      // its own picker. A picker's `multiple` reads as `selectMultiple` and `showDirectoryPicker` as
      // `selectFolder`. Its `types` read as `accept` only with `excludeAcceptAllOption: true`, each
      // type's MIME keys and extensions joined by commas (`{ "image/png": [".png"] }` → `image/png,.png`);
      // otherwise the browser's own picker would offer every file, so `accept` is absent. `startIn` and
      // `id` name places on the machine's own disk and are not sent.
      kind: "fileChooser";
      pageId: string;
      messageId: string;
      mode: "selectSingle" | "selectMultiple" | "selectFolder";
      accept?: string; // the input's own `accept`, or a picker's as above, which the device's picker honors
    }
  | {
      // A file the page saved for this device: a download its press or key started, or a write the page
      // finished through a handle its picker gave. Its bytes follow as `savePart` elements, and the device
      // saves it through its bridge, one save at a time: the service starts a device's next save only
      // once the last is acknowledged. A held save is sent again, whole, when the device opens Preview
      // on the session again. The device writes `fileName` cleaned as the service cleans a staged name.
      // A save no person started, an agent's own click or a workflow step, never reaches a device: it
      // is kept in the session's browser-output folder on the host the browser runs on, its path
      // named in the tool result.
      kind: "save";
      pageId: string;
      messageId?: string; // the press or key that started a download; absent for a picker's write
      saveId: string;
      fileName: string;
      folderPath?: string; // the file's path inside a folder the device picked, as `sub/b.txt`
      size: number; // bytes
      isHeld: boolean; // sent when the device came back; the device shows `<fileName> is ready to save` over `Save` and `Cancel`
    }
  | {
      // One part of a save, at most 256 KiB of the file's bytes, the size of a shared port's buffer, so a
      // part's message never holds a shell's typing on the same channel behind a message near the
      // frame's 4 MiB attachment cap; under the channel's backpressure, with no cap on the
      // file's size. A device that loses its stream before `isLastPart` throws the `saveId` away.
      kind: "savePart";
      pageId: string;
      saveId: string;
      part: Uint8Array; // a `Bytes<1, 262144>` attachment: this part's bytes
      isLastPart: boolean;
    }
  | {
      // A save canceled because staging it would leave under 2 GiB free on the staging folder's volume:
      // the pane reads `<fileName> wasn't saved: <machine name> is low on disk space`.
      kind: "saveCanceled";
      onThisComputer?: true; // set only by the receiving desktop's own service for its staging volume
      pageId: string;
      fileName: string;
    };

interface PreviewScreencastAcknowledgeRequest {
  sessionId?: SessionId;
  pageId: string;
  ackToken: string;
}

// Points are frame pixels; the service maps them to page points from the frame's metadata, the size
// held and the page's zoom factor.
type PreviewDeviceInput =
  | {
      kind: "mouse";
      type: "press" | "move" | "release";
      x: number;
      y: number;
      button: "none" | "left" | "middle" | "right";
      clickCount: number;
      modifiers: number; // Alt 1, Ctrl 2, Meta 4, Shift 8
    }
  | { kind: "wheel"; x: number; y: number; deltaX: number; deltaY: number; modifiers: number }
  | {
      kind: "touch";
      type: "start" | "move" | "end" | "cancel";
      points: Array<{ x: number; y: number; id: number }>;
    }
  | {
      kind: "key";
      type: "down" | "up";
      key: string;
      code: string;
      text?: string;
      modifiers: number;
    };
interface PreviewScreencastInputSendRequest {
  sessionId?: SessionId;
  pageId: string;
  input: PreviewDeviceInput;
}
interface PreviewScreencastInputSendResponse {
  messageId: string;
}

// Refused with `preview.editRefused` where the page took other input after the menu opened; the
// pane reads `The page changed before that could run.`
interface PreviewScreencastEditRequest {
  sessionId?: SessionId;
  pageId: string;
  messageId: string; // the menu's
  edit: { kind: "paste"; text: string } | { kind: "selectAll" } | { kind: "cut" };
}
// The reply of `preview.screencast.edit` and `preview.page.edit`.
interface PreviewMenuEditResponse {
  applied: true;
}

type PreviewScreencastFileStageStartRequest = Omit<
  ArtifactIngestStartRequest,
  "sessionId" | "runId"
> & {
  pageId: string;
  messageId: string;
};
interface PreviewScreencastFileStageCompleteResponse {
  artifactId: ArtifactId;
}
interface PreviewScreencastSaveReadRequest {
  sessionId?: SessionId;
  pageId: string;
  saveId: string;
  offset: number;
}

// For a session, files from the device’s picker are staged on the machine first through the
// ArtifactIngest trio, so its bounds and refusals (`artifact.tooLarge`,
// `artifact.ingest.capacityExhausted`) apply and no request holds a whole file; the staged
// artifacts are the session's and go with it. The page reads a file's name from its path, so the
// service copies each into the session's staging folder under the name the ingest recorded,
// cleaned, and deletes an input's copies when the page loads another document or closes, or the
// session ends; a picker's stay until the session ends. For a picker the service drops the copies
// on the page instead of setting them on an input. An empty list is a cancel, which sets no file.
// More than one only for a `selectMultiple` or `selectFolder` chooser. A `path` that is empty,
// absolute, holds an empty, `.` or `..` segment, or is missing from a `selectFolder` answer is
// refused with `preview.filePathRefused`, setting and dropping nothing.
interface PreviewScreencastFileChooseRequest {
  sessionId?: SessionId;
  pageId: string;
  messageId: string; // the chooser's
  // For a session page, use the id from `artifact.ingest.complete`. For a sign-in page, use the
  // temporary id from `preview.screencast.fileStage.complete` for this chooser only.
  // For `selectFolder`, include the file's `/`-separated path within the folder, as in `sub/b.txt`.
  files: Array<{ artifactId: ArtifactId; path?: string }>;
  folderName?: string; // the picked folder's own name, for `selectFolder`
}
interface PreviewScreencastFileChooseResponse {
  set: number; // how many files the page received: set on the input, or dropped for a picker
}

// The device has written a save's last part where its host keeps it; the service then deletes its copy.
interface PreviewScreencastSaveAcknowledgeRequest {
  sessionId?: SessionId;
  pageId: string;
  saveId: string;
}

// Site data is ONE set per machine, shared by every page, the tools and workflow steps, with per-site
// forgetting — not a partition per session. Rows are keyed per registrable domain; `origin`
// (`scheme://host:port`) names the site, and a clear or a forget covers its whole registrable domain,
// because a per-origin clear leaves a parent-domain cookie behind. On the headless host a site's cookie
// clear is `Storage.getCookies`, then `Storage.setCookies` with `expires: 0` for each cookie whose domain
// falls in the row's registrable domain (`psl`), which Chromium stores as already expired and so deletes;
// `Forget` adds `Storage.clearDataForOrigin {origin, storageTypes: "all"}` for each origin the row lists.
interface BrowserSiteDataListResponse {
  // `hasCookies` is true while the site holds at least one unexpired cookie (the row reads `Saved cookies`
  // and carries `Clear cookies`) and false while it holds other saved data and no cookie (`Saved site
  // data`, carrying `Sign in`). No member says whether the person is signed in, because a saved cookie
  // proves neither.
  sites: Array<{ origin: string; sizeBytes: number; lastUsedAt: string; hasCookies: boolean }>;
}
// The site `browser.siteData.forget`, `browser.cookie.clear` and `browser.site.signIn` act on.
interface BrowserSiteRequest {
  origin: string;
}
interface BrowserSiteDataForgetResponse {
  origin: string;
  forgotten: true;
}
interface BrowserSiteDataClearResponse {
  cleared: true;
}
// Clears the site's cookies and nothing else — its storage, cache and service workers stay — and claims
// nothing about whether the person is signed out.
interface BrowserCookieClearResponse {
  origin: string;
  cleared: true;
}
// When the sign-in page closes (`preview.signInPage.close`, from a device or from main as its
// window closes), the Browser page reads `browser.siteData.list` again.
interface BrowserSiteSignInResponse {
  pageId: string; // the sign-in page, which a device with no desktop subscribes to by itself
}
// Why the headless browser cannot start here. `installStep` is the command that fixes it, shown as
// text and never run, since it needs an administrator: for missing libraries it installs them; for
// AppArmor's restriction on unprivileged user namespaces it installs a profile allowing the
// fetched shell's path. A service running as root with the sandbox on has no command.
type BrowserChromiumCannotStart =
  | { reason: "missingSystemLibraries"; installStep: string }
  | { reason: "sandboxRefused"; installStep: string }
  | { reason: "sandboxAsRoot" };
interface BrowserChromiumReadResponse {
  source: "desktop" | "chrome" | "edge" | "chromeForTesting"; // `desktop`: the desktop app's own
  version: string;
  fetchedAt: string | null; // set exactly for Chrome for Testing's headless shell
  cannotStart: BrowserChromiumCannotStart | null;
  // The version a fetch is fetching now, whoever started it, `Fetch it again`, a session's first
  // browser call or a sign-in; absent when no fetch runs. A sign-in's fetch shows here.
  fetchingVersion?: string;
}
// `preview.browser.cannotStart`, refusing `preview.page.open`, `.navigate` or `.activate`, carries
// the same reading as its `data.fields`.
interface BrowserChromiumFetchResponse {
  started: true; // a fetch already running is joined, not repeated
}

// The main process's page-host leg (the second table above).
interface PreviewPageTargetReportRequest {
  pageId: string;
  targetId: string;
  // Absent on registration. In use while shown, marking or saving a download.
  visibility?: { revision: number; inUse: boolean };
}
interface PreviewPageViewCloseRequest {
  page: { pageId: string; sessionId?: SessionId }; // only a sign-in page has no session
  ifHidden?: { targetId: string; revision: number };
}
interface PreviewPageViewCloseResponse {
  closed: boolean;
}
// The reply of every report and of `preview.page.debugger.send`: the receiving end took it.
interface PreviewReceivedResponse {
  received: true;
}
// One debug-protocol message, carried verbatim: a command on the send, a reply or an event on the report.
// The one event main holds back is a `Page.fileChooserOpened` a press at the machine may have raised.
interface PreviewPageDebuggerMessageRequest {
  pageId: string;
  viewportInput?: true; // device coordinates already account for the fitted viewport
  inputId?: string; // only on an input command, independent of the connection’s debugger sequence
  message: string;
}
// The menu a press main relayed raised, named by that relayed message's id; main sends none where
// another press at that moment could have raised the same menu.
interface PreviewPageMenuReportRequest {
  pageId: string;
  messageId: string;
  menu: {
    point: { x: number; y: number }; // view points, where the view's `context-menu` reports it
    frameAddress: string;
    linkUrl?: string;
    isEditable: boolean;
    canCut: boolean;
    canCopy: boolean;
    canSelectAll: boolean;
    selectionText?: string; // absent where `editFlags` allow no copy, as in a password field
  };
}
// The staging folder main writes a relayed download into, read once per connection.
interface PreviewPageStagingFolderReadResponse {
  folder: string;
}
// A press or key at the machine reached the page, sent once after each relayed input to that page, so
// the service knows the person at the machine owns the page's next download or picker call.
interface PreviewPageLocalInputReportRequest {
  pageId: string;
}
// Main started or stopped holding an agent's size for the page (`Fill pane`, the session's end).
interface PreviewPageSizeReportRequest {
  pageId: string;
  isHeld: boolean;
}
// The reply of `preview.page.siteData.carry`: the daemon has read main's cookies and storage.
interface PreviewPageSiteDataCarryResponse {
  carried: true;
}
// The sign-in page `browser.site.signIn` opened, under the page id the daemon minted.
interface PreviewSignInPageOpenRequest {
  streamed: boolean; // a remote sign-in uses the same partition without opening a local window
  pageId: string;
  origin: string; // the site's origin, `scheme://host[:port]`
}
// The inputs that raise a page's menu on one operating system; `PREVIEW_MENU_TRIGGER_SETS` holds
// one per `darwin`, `linux` and `win32`.
interface PreviewMenuTriggerSet {
  rightButton: "press" | "release";
  hasControlLeftPress: boolean;
  contextMenuKey: "press" | "release"; // the key alone, at its down or its up
  hasShiftF10Press: boolean;
}
// A download a relayed input owns, which main's `will-download` handler wrote to
// `<staging folder>/<fileId>`. Main registers the start before resuming and reports the same
// page, input, file id and name at completion. The service resolves
// `fileId` inside its folder itself and refuses one that is not an id main minted with
// `preview.filePathRefused`.
interface PreviewPageDownloadReportRequest {
  pageId: string;
  messageId?: string; // the last relayed input, absent if a local press overlapped it
  fileId: string; // a random id main minted for this download
  fileName: string; // the item's own name, which Chromium has already cleaned
  // DownloadItem's `done` state, or `lowDiskSpace` where main canceled the download because it
  // would leave under `PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES` free on the staging folder's volume
  state: "started" | "completed" | "cancelled" | "interrupted" | "lowDiskSpace";
}
// `accepted` registers the start or accepts a finished file to send or hold for its owner, which
// says nothing yet about its delivery, or, where no person started it, to keep in the session's
// browser-output folder. On `refused`, main removes its staged file, if any.
interface PreviewPageDownloadReportResponse {
  verdict: "accepted" | "refused";
}
// A desktop app reaching another machine: its own service, through which the stream runs, keeps a
// save's parts in its staging folder instead of passing them to the renderer, and main reads them from
// `offset` once the system save dialog has a path, so no part crosses the renderer or the window's IPC.
// This read requires the same local desktop selection, initialized link and live page stream. The
// service announces the save only after staging the declared size and checking the final marker.
// A zero-byte save has no incoming part. The last read, including an empty one, sets isLastPart.
interface PreviewSaveReadRequest {
  saveId: string;
  offset: number;
}
interface PreviewSaveReadResponse {
  part: Uint8Array; // a `Bytes<0, 262144>` attachment
  isLastPart: boolean;
}
// Refused with `preview.editRefused`, changing nothing, once that menu is no longer the page's
// current one.
interface PreviewPageEditRequest {
  pageId: string;
  messageId: string; // the menu's
  edit: { kind: "paste"; text: string } | { kind: "selectAll" } | { kind: "cut" };
}
interface PreviewPageCookieClearRequest {
  domain: string; // the site's registrable domain
}
interface PreviewPageSiteDataClearRequest {
  origins?: string[]; // absent clears every site
}
// The reply of `preview.page.cookie.clear` and `preview.page.siteData.clear`.
interface PreviewClearedResponse {
  cleared: true;
}
// `PreviewPageCookieList*` and `PreviewPageCookieUpdate*` carry the cookies as the contract's own
// `PreviewCookie` (its Rust type in `crates/sidekicks-contracts/src/preview/page_host.rs`, generated
// into `crates/sidekicks-contracts/js/src/generated/preview/page-host.ts`): `name`, `value`, `domain`, `path`, `expires`
// (seconds, `-1` for a session cookie), `httpOnly`, `secure` and `sameSite` (`Strict`, `Lax` or
// `None`), `expires` mapped to Electron's `expirationDate` on write.
```
