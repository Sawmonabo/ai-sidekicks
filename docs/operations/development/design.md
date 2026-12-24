# Design rules

How every screen of the app is drawn and worded. Each rule is one sentence, with one example to follow and one to avoid, both from our own screens. A new screen, line or control is checked against every rule before it is drawn.

### What earns a place on screen

1. **A line, label, badge or hover is on screen only when the person needs it to act, or would be misled without it.**
   - Do: the saved pane widths cannot be read at launch, so the panes open at their usual widths and nothing is said.
   - Don't: a sentence under a button to explain why it is gray.

2. **When the app changes something by itself that the person will notice or lose, it says so once, in one line, where the change shows.**
   - Do: `Terminal restored` between a terminal's old output and its new prompt, after an update restarts it.
   - Don't: a silent change, or a banner for it.

3. **A result the screen already shows gets no line of its own.**
   - Do: a revoked rule's row goes, and nothing else is said.
   - Don't: a line saying a server was added, beside its new row.

4. **A control that can never act here is left out; one that can act after a step stays, disabled.**
   - Do: a run that waits on the person shows `Cancel` and `Waiting on you`.
   - Don't: a gray `Resume` with a hover and a sentence to explain it.

### Where a message goes

5. **A failed or refused act is said where the person pressed, as `Couldn't <action> · <cause>`, and closes nothing; a press in the sessions list or a picker only opens something, so it cannot fail, and a palette command that acts does its work after the palette closes, so none of those three holds such a line; `Open folder…` adds a project, so it is the one press in a picker that can fail, and its failure is said under it.**
   - Do: `Couldn't start terminal · Working folder gone` in the terminal pane, with the open terminals left as they are.
   - Don't: closing the pane and putting a line under the session header.
   - Do: pressing `payments-api` in the New session picker opens the draft; a start that fails reads `Send failed · Working folder gone` at the first send, and a repository whose folder is known to be gone is not listed.
   - Don't: `Couldn't start session · folder is gone` under the picker's rows, or `Couldn't interrupt · turn already ended` on a palette row.
   - Do: `Couldn't attach · Permission denied` under `Open folder…` in the New session picker, until you pick again or close it.

6. **The session header holds the title and its controls, and the strip under the message box holds the project, the worktree and the Sidekicks badge; no message goes in either.**
   - Do: a provider that skipped part of its settings file says so in one faint line in the conversation, where the provider started.
   - Don't: `undo paused` beside the folder name under the message box, or `Inspector failed` under the title.

7. **The working line above the message box says what the session is doing now; a state of the whole session is said once, there, with its fix as its button; a notice about the app or the machine, such as a file the app could not read or an app to update on another computer, never goes there (rule 18); no other message goes under the header, across the top or along the bottom of the window, and no state is said in two places.**
   - Do: `Connection lost · Reconnecting…` on the working line while the app retries by itself, then `Connection lost · Not connected` with `Retry` at its end once it has stopped trying; `Waiting for approval on Studio Mac · 0:50` in amber while the session waits on an answer there.
   - Don't: a banner under the header, `Reconnecting…` on the working line and again in a pane, `Retry` while the app is still retrying, or a notice to update the app on another computer, on the working line.

8. **Nothing the person needs in order to act, and no error, lives only in a hover; a hover names an icon or gives the exact figure, and the same words are its accessible name.**
   - Do: a status dot whose hover reads `Waiting on you`.
   - Don't: a refusal's cause given only as the hover of a grayed control.

### How a message leaves

9. **A line about something that already happened carries an `×` or clears at the person's next action; a line about a state that is still true stays, and leaves by itself when the state ends.**
   - Do: `Couldn't read keyboard map` over `Shortcuts unchanged` in a toast with an `×`; `Connection lost · Reconnecting…` until the connection is back.
   - Don't: an event's line with no way to close it.
   - **Sidekicks exception.** On the Sidekicks page, a short note after a save, export or import appears at the bottom right for 5 seconds. It holds while the pointer rests on it or the window is in the background, then fades. A skipped file stays visible as a failure in the list.

10. **A failure the person has to deal with stays until it is fixed or closed, and goes the moment its cause is fixed; it never rides only on a note that fades.**
    - Do: `Not delivered · Retry · Edit` on the message's own row.
    - Don't: a ten-second note at the window's foot as the only sign that a message was blocked.

### Words

11. **On-screen words are labels: a short title and at most one short line, a spaced `·` between parts, no full stop, no `your`, and no provider's name unless the provider is the fact; a name cut to fit ends in `…`, and a line never names a thing that is no longer on screen.**
    - Do: `No matching servers`; `Couldn't start terminal · Working folder gone`; `Queued` under a held message; `2 messages undone` over the messages an undo folded.
    - Don't: `No server in the registry matches that.`; `Waiting to be delivered`; `Restored to before fix the test` over messages that no longer show.

12. **On the working screens a control gets no sentence under it; a row in Settings may carry one line that says what it does.**
    - Do: on Settings › Keyboard, `Review` over `Shows or hides the review pane beside the transcript.`
    - Don't: `Approve it or reject it in the step that is waiting.` under a workflow run's buttons.

### Look

13. **Text comes in a small fixed set of sizes and three inks: the main ink for what the person is working on, the secondary and the faint ink for everything that orients or controls.**
    - Do: a session's title in the main ink and its age in the faint ink.
    - Don't: a new in-between size for one label.

14. **Code lettering is for code, commands, paths, terminal output, a tool row's label, and the project and the worktree under the message box; any other name the app shows is in the text face.**
    - Do: `pnpm test --filter payments-api` and the row's `Command` label in code lettering.
    - Don't: a session's title or a button's label in code lettering.

15. **Color marks a state or a tool's kind and never stands alone: red for a failure, amber for waiting on the person, the accent for the one main action, a tool's own hue on its icon and its count; where nothing needs the person there is no mark.**
    - Do: a red mark with `1 failed` on a group's header; `Edit 1 · Command 1` in the two tools' hues.
    - Don't: a red box round a question when nothing failed.

16. **The header's `Review` and `Preview` buttons keep their thin outline, a picker under the message box is flat and takes a faint ground under the pointer, a row in the sessions list is one line, with its second fact on hover and in what the row opens, and a drag handle sits beside the thing it moves.**
    - Do: `+18 −6` in a thin outlined button in the header; the model's name under the message box with no box round it; a dot, the session's title and its age on one line; a queued message's grip to the left of the message, level with it.
    - Don't: two numbers in the header with no outline, which read as a label; a second line under every session's row for the branch; the grip as one more button in the row of actions under the message.

### Retrying

17. **What the app does by itself it retries by itself first; a retry button shows only once its own tries have run out, never while it is still trying.**
    - Do: `Connection lost · Reconnecting…` while the app retries, then `Connection lost · Not connected` with `Retry` at its end; `Couldn't load queued messages` with `Try again` only after the app's own re-reads have failed.
    - Don't: `Retry` beside `Reconnecting…`, or a failed read that shows `Try again` at its first failure.

### Notices and lists

18. **A notice about the app or the machine reads in its own place where it has one, and where it has none on the screen you are on it is a toast at the bottom right of the window, with an `×`: its title says what could not be done, its second line what stays as it was or what to do, in gray when nothing is left to fix; a toast about another session names it, and a press opens that session.**
    - Do: `Couldn't verify update` with `Try again` in the update block on Settings › General, its own place; `Couldn't read appearance file` over `Appearance unchanged` in a toast, with an `×`, when the app opens; `Can't answer from this computer` over `Update the app on Studio Mac` in a toast, naming the session when you are in another one.
    - Don't: a banner across the top of the window, a toast in the middle of the conversation, or the notice on the working line.

19. **Where the app can keep a list from failing it does, and says nothing; a list that still cannot load says so in one quiet gray line where its rows would be, and `Try again` joins it only once the app's own tries have failed.**
    - Do: a provider whose models cannot be read is left out of the `Commit and pull request text` list, with no line; `Couldn't load sessions` in gray in the sessions list while the app tries again by itself.
    - Don't: the line in its error look, with `Try again` at the first failure.

### Marks and tool words

20. **An agent's mark, a tool's icon and a workflow step's icon are drawn in outline in their own color, with nothing filled behind them.**
    - Do: an agent's robot in outline in its own color on its row; a workflow step's globe alone.
    - Don't: a white robot on a filled circle, or a step's icon on a tinted square.

21. **A tool's word is PascalCase on every provider, and a group's header reads each word and then its count.**
    - Do: `Read 3 · Edit 2`; `Sidekick 4 · 3 running`, then `Sidekick 4` once all have finished; `AddToCart` for a page's `add_to_cart`.
    - Don't: `dispatched 3 sidekicks, 1 more by them`, or a count before its word.

### What keeps its words

22. **These keep all their words and facts, whatever rules 1 to 17 would cut: `Pause` and `Interrupt` as words and the token count on the working line, an approval card's reason lines, the message box's placeholder, a dispatched subagent's row, the tool rows and the lines on Settings › Keyboard.**
    - Do: `Waiting for approval · 0:49 · ↓ 8.4k · 3 of 5 tasks · Pause · Interrupt` on the working line; a subagent's row with its model, its effort and its counts.
    - Don't: `Pause` and `Interrupt` cut to two icons, or a subagent's model and effort moved to a hover.
