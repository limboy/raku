# Changelog

All notable changes to Raku. This file is the **source of truth for the release
notes shown in the in-app updater**: [`scripts/release.ts`](scripts/release.ts)
extracts the section whose heading matches the version being released
(`Cargo.toml`) and publishes it next to the update, so Sparkle shows it in
the update prompt.

Format follows [Keep a Changelog](https://keepachangelog.com). Add a new
`## [<version>]` section at the top for each release, matching the version you
set in `Cargo.toml`.

Write release notes for the final product users receive, not the development
history. When a feature is still unreleased, fold its fixes and refinements into
the original feature bullet instead of adding separate entries for them.

## [unreleased]

- Say so when an agent goes quiet: after 3 minutes without a response, the working row shows "No response from Antigravity for 3m" (or whichever provider it is) until it answers. It stays hidden while a command, tool, or subagent is running, or while the agent is waiting for you
- Exported sessions, and sessions attached to a message, show their status and when they were last active. Agents reading your history see both too, and session listings include status

## [4.6.0] - 2026-12-31

- Thinking rows no longer use your Text Generation model, which made a request after every thought. They show the thought's opening line instead, and the model is still used for session titles, commit messages, and subagent descriptions
- Hide Antigravity's internal `/goal` completion markers from streamed replies

## [4.5.1] - 2026-12-30

- Fix typing and hover stopping after closing a focused browser tab
- Fix web pages in the browser panel stealing keyboard focus from the message box when they auto-focus or an agent interacts with them

## [4.5.0] - 2026-12-30

- Ask an agent to send work to another project: it starts a new session there, which you can open from the conversation. The new session has the same access as the one that sent it, and Raku asks first unless that is Full access
- Run a scheduled task in one of your projects, so it follows that project's instructions and works on its files
- Scheduled tasks with Read & write access can use your subagents, open browser, terminal, and simulator tabs, and send work to another project once per run. Their tabs open in the background and close when the run ends
- See what a scheduled task is doing while it runs, with every step, its time, and how long it took, and a button that shows the tabs the run has open. Afterwards, click "Scheduled run" above a result to see how it came about
- Runs of a scheduled task may take longer before Raku stops them: 10 minutes for Read-only and 30 for Read & write
- Fix a right-click menu coming back, and the message box keeping its cursor, after you scrolled its message out of view
- Fix scheduled tasks posting a half-finished reply as the result when the agent failed or quit partway through
- Fix agent processes staying open after their task was closed or left idle, which could make new messages fail with "failed to execute git" after a few hours

## [4.4.4] - 2026-12-29

- Type `/` or `@` in Quick Entry to pick commands, prompts, skills, agents, and project files, as in the main composer
- Quick Entry remembers the last project and model you picked, even after restarting Raku

## [4.4.3] - 2026-12-28

- Show the Quick Entry shortcut next to its item in the File menu
- Fix the "Off" option for the Quick Entry shortcut showing an internal name in Settings
- Rename the Appearance settings page to General, and group its options under Appearance and Behavior
- Bounce at the top and bottom of the transcript, Side Chat, sidebar, diff and file panels, and Settings when scrolling with a trackpad, like other Mac apps
- Fix wide tables sliding sideways when scrolling up or down over them, in table previews and in replies

## [4.4.2] - 2026-12-28

- Fix clicking items in the composer autocomplete popup so selecting a file, command, or agent inserts it instead of closing the popup

## [4.4.1] - 2026-12-27

- Right-click a project in the sidebar to pin it to the top of the list, reveal it in Finder, or copy its path
- Show images in Markdown file previews, including paths relative to the file, and click one to enlarge it

## [4.4.0] - 2026-12-26

- Add a global Quick Entry floating panel (⌥Space by default, configurable in Settings or via the Command Palette) to start a task from any app — choose a project and model inline, press Enter to send in the background, or ⌘Enter to open it in Raku
- Transcript summaries are short and consistent again: every group shows counts, such as "Ran 3 commands · 2 file edits". Expand one to see the details

## [4.3.1] - 2026-12-26

- Add a read-only `session_history` tool so agents can check conversation overviews, list sessions, search messages, and read excerpts in the current project or across all projects (unavailable in side chats)

## [4.3.0] - 2026-12-25

- Center the text input caret vertically within each line
- Commands Antigravity is running can now be stopped one at a time from Background processes, without stopping the turn
- The message field in side chats and subagent panels is more compact, and its buttons match the task composer's. While the agent works, a send button now appears beside Stop once you type
- Messages you send to a running subagent no longer cost the task its report. The report now mentions what you told the subagent while it worked. A message that comes too late for that runs after the report is handed over. A message sent while a subagent is still starting now joins its work instead of waiting for it to finish
- Stopping a subagent no longer throws away its work. The task gets everything it had written so far, marked as incomplete
- See what each subagent is doing, such as "Reading theme.rs", and for how long, right on its row in the task. A finished one shows how long it took. When a task goes back to a subagent, that row can open it too
- Subagents now write shorter reports, so they take up less of the task's context. A very long one is saved to a file in the project that Git ignores, and the task gets its start, its end, and the path to the rest
- Write a subagent's description with AI from the button in its field in Settings → Subagents. It works from a few rough words or none, plus the agent's settings, past tasks, and public info about its model, and one press undoes it. Agents without a description are now marked in the list
- Run a new task in its own Git worktree, or in one the project already has, from the new chip below the composer. Each project remembers whether its new tasks start in a new worktree. If a worktree can't be created after you switch to another session, your prompt stays in its session
- Update Claude Code, Codex, Pi, and Antigravity from Settings → Providers when a newer version is out. The page now looks for installed agents whenever you open it, so the Refresh button is gone
- Prompt Predictions now work with Pi and Antigravity too. Restart Pi sessions that are already open to turn them on
- Name the work in transcript summaries, such as "Read theme.rs · Edited mod.rs", instead of counting it. Groups of more than three actions still show counts
- Show running tasks, subagents, and schedules in a neutral color, so the ones that need you or failed stand out
- Remove message link copying and deep-link handling

## [4.2.1] - 2026-12-25

- Fix a crash when a notification or shortcut switched tasks while a menu such as the model picker was open
- Record what went wrong in `~/Library/Application Support/Raku/panic.log` when Raku crashes from an internal error, so you can attach it to a bug report
- Approve terminal commands once for the whole session with "Allow all terminals for session". Raku asks again after you take back control of a terminal or switch to a stricter access mode
- Show a terminal, browser, or simulator tab an agent can control with a compact open-lock badge
- Fix "Send output" for a failed terminal command attaching an earlier command's output, or cutting off the start of long output

## [4.2.0] - 2026-12-24

- Fix parallel group chat rounds letting members who start later see replies already given in the same round
- Name each member and its model when you export, copy, or link a group chat, instead of labeling every reply "Assistant"
- Start new group chats with every member answering at once; pick one member or "In turn" when you create or edit the group
- Mention another member when you reply in a group chat to ask them about it: only the members you mention answer, not the one you replied to
- See who will answer each group chat message before you send it, and change that or the reply order for that message only
- Members you mention in a group chat now answer in the order you mention them when replies are set to "In turn"
- Edit and resend a message in a group chat. Everything after it is removed, files members changed since then are restored, and the members it goes to answer again
- Add an iOS Simulator tab to the right panel, so you can boot, view, and control iPhone and iPad simulators without leaving Raku (requires Xcode 27 or later)
- Let agents inspect and control the simulator to check their own work
- Add simulator controls for rotation, device bezels, zoom, appearance, keyboard, location, screenshots, screen recording, and annotations
- Show Antigravity's questions as a form you can answer, instead of a list in its reply

## [4.1.0] - 2026-12-24

- Add an iOS Simulator tab to the right panel, so you can boot, view, and control iPhone and iPad simulators without leaving Raku (requires Xcode 27 or later)
- Let agents inspect and control the simulator to check their own work
- Add simulator controls for rotation, device bezels, zoom, appearance, keyboard, location, screenshots, screen recording, and annotations
- Show Antigravity's questions as a form you can answer, instead of a list in its reply

## [4.0.0] - 2026-12-23

- Add a command line tool: run `raku .` to open the current directory as a project, or `raku send "<prompt>"` to start a task in the background. Install it with **Install Command Line Tool…** in the app menu
- Move a session to another project from its context menu. The conversation continues in the new project
- See your activity as a heatmap from the calendar button above the session list, and select a day or drag across a range to show only the sessions you worked in then
- Group the last seven days of sessions by day, with shorter labels for older weeks
- List Favorites and Scheduled without date headings
- Improve the Favorites filter when nothing is starred by showing a dedicated page that explains how to add a favorite

## [3.11.1] - 2026-12-22

- Add session favorites: star sessions from their context menu and browse them across projects with the new Favorites filter in the sidebar

## [3.11.0] - 2026-12-22

- Add session favorites: star sessions from their context menu and browse them across projects with the new Favorites filter in the sidebar

## [3.10.1] - 2026-12-21

- Refine the session search palette layout, shortcut hints, and keyboard navigation
- Limit message highlighting to direct message jumps so jumping from search no longer leaves a persistent highlight
- Remove the bookmark indicator from saved messages and simplify the save confirmation

## [3.10.0] - 2026-12-19

- Add opt-in Prompt Predictions: an empty composer suggests the next prompt after a completed turn for Claude Code and Codex, with Tab or Right to insert and Escape to dismiss
- Move Settings into its own window
- Keep the project list visible by default until manually hidden
- Group the model picker into Favorites and provider sections with Claude Subscription and ChatGPT Subscription headings
- Rename the Supervised runtime mode to Ask and refine runtime mode icons, descriptions, and Full Access warnings
- Keep background subagent reports in the turn that delegated them
- Show sent image attachments as square thumbnails

## [3.9.0] - 2026-12-19

- Add a GitHub-style code theme across the editor, diffs, and code blocks
- Add Code font and Code font size settings for the editor, diffs, code blocks, and tool output
- Add a code review findings sheet for Claude Code with a diff walkthrough and fix requests
- Add macOS Look Up and improve text selection across the transcript and file panels
- Rename Automations to Scheduled
- Show running task names in the quit confirmation
- Keep image attachments at a fixed height with their natural aspect ratio
- Fix selection autoscroll when dragging past the edge of a scrolling panel
- Scroll wide Markdown tables horizontally instead of clipping them
- Normalize sidebar panel toggle icon sizes and update the environment summary icon

## [3.8.0] - 2026-12-18

- Add a built-in browser powered by native WKWebView, with host tools agents can use
- Redesign the right panel launcher and simplify sharing surfaces with agents
- Notify when a group round completes, with retry-aware outcomes
- Adjust sidebar icon size and titlebar padding
- Drop Linux and Windows support; Raku is now macOS-only

## [3.7.0] - 2026-12-17

- Add a built-in browser powered by native WKWebView, with host tools agents can use
- Redesign the right panel launcher and simplify sharing surfaces with agents
- Notify when a group round completes, with retry-aware outcomes
- Adjust sidebar icon size and titlebar padding
- Drop Linux and Windows support; Raku is now macOS-only

## [3.6.0] - 2026-12-16

- Preview matching messages alongside search results, filter by project, date, or saved status, and jump to highlighted text in the conversation
- Save individual messages, browse them with `is:saved` in search, and copy links to specific messages
- Show an hourglass indicator on projects with background tasks
- Improve reliability of the background daemon, session saving, and terminal input
- Add keyboard navigation between tabs
- Improve responsiveness of the right panel

## [3.5.5] - 2026-12-15

- Fix the composer not blurring when clicking outside it
- Add keyboard-focusable info tooltips to routine dialog fields
- Show only the selected count in the group chat member label
- Hide the project sort tooltip while its menu is open
- Disable Export Conversation when the task is empty

## [3.5.4] - 2026-12-15

- Fix the composer caret getting stuck after closing a menu during a session switch

## [3.5.3] - 2026-12-15

- Add running-process badges to projects in the sidebar
- Remove the sidebar number shortcuts
- Show live OpenCode model names in the model catalog

## [3.5.2] - 2026-12-14

- Fix relative Markdown image and file links so they resolve against the workspace
- Refine toast layout, icons, and typography
- Use the text color for the right panel refresh icons

## [3.5.1] - 2026-12-13

- Add sticky section headers to the sidebar list
- Add a project sort menu that remembers your ordering preference
- Add a project context menu with a remove action
- Remove the Needs Input and Running sidebar filters
- Add a toggle to show or hide the right panel file tree, and reset the Files tab to its root on close
- Stabilize the transcript scrollbar while scrolling long conversations

## [3.5.0] - 2026-12-13

- Split projects and sessions into a three-column workspace with an animated project sidebar
- Give project rows full-width hover and selection backgrounds, with shortcuts shown for every sidebar footer action
- Keep the session header on a single line
- Show a running indicator on idle sessions that still have a background process

## [3.4.0] - 2026-12-12

- Remove anonymous usage analytics and the Share anonymous usage data setting, so Raku no longer sends any telemetry

## [3.3.0] - 2026-12-12

- Add a project picker to the composer, plus a New task button and an All projects choice in the sidebar
- Add queued follow-up messages to side chats and subagents, with edit, remove, and send-now controls
- Show an hourglass on tasks waiting on subagents, and surface a subagent's pending approval on its task
- Add Codex support for MCP input requests, secret answers, network and additional permission approvals, and one-time command approvals
- Apply Codex model, reasoning effort, service tier, and plan mode changes to the running session without restarting it
- Send attached images and audio natively to Codex, including when steering a running turn
- Show more Codex activity and notices, including tool progress, review mode, hooks, authentication recovery, and safety checks
- Improve Codex usage limits, session resume and history import, and rewind

## [3.2.12] - 2026-12-10

- Add Antigravity session forking and send attached images with Antigravity prompts
- Start Antigravity MCP servers eagerly so tools are available from the first turn
- Support Claude Code elicitation requests, including prefilled answers, in the composer
- Keep Claude permission mode and reasoning effort in sync with the running session, reverting if the change is rejected
- Refresh Claude slash commands when the bridge reports updates
- Fix stale subagent task runs overwriting resumed tasks

## [3.2.11] - 2026-12-10

- Let Antigravity sessions delegate to Raku subagents in the foreground or background
- Show estimated Pi session cost in the usage panel
- Send attached images with prompts and steers when the Pi model supports image input
- Show pending Pi steers above the composer and return them to the queue if the turn ends before delivery
- Show Pi extension notices in the transcript and status messages above the composer
- Let you add focus instructions when choosing `/compact` for Pi or Claude Code

## [3.2.10] - 2026-12-07

- Retire the built-in explore subagent
- Add drag reordering to subagents in settings

## [3.2.9] - 2026-12-07

- Keep the sidebar always visible and choose the project from it

## [3.2.8] - 2026-12-04

- Replace snapshot backups with folder backups and a staged restore

## [3.2.7] - 2026-12-03

- Render pasted text in the right panel as markdown by default, with a header toggle for plain text
- Generate commit messages with the Text Generation model by default, falling back to the session's model

## [3.2.6] - 2026-12-03

- Replace the sidebar history title and filter icon with a full-width select showing the current filter
- Auto-size prompt text fields within height bounds

## [3.2.5] - 2026-12-02

- Group sidebar sessions by calendar week with ISO week labels

## [3.2.4] - 2026-12-02

- Add custom system prompts per provider and per model in Settings → Providers
- Fix Pi sessions losing their tools when resumed
- Fix highlight in scrollable dropdown rows not reaching the card width

## [3.2.3] - 2026-12-02

- Allow multiple agents to write in parallel in group chats without a project

## [3.2.2] - 2026-12-01

- Fix agy failed model calls and declined tool access being shown as successful replies
- Add Retry for failed member replies in group chats, asking only that member again

## [3.2.1] - 2026-12-01

- Add Generate title for sessions, using the model chosen under Text Generation in Settings

## [3.2.0] - 2026-12-01

- Improve session search ranking, with better snippets for CJK text and clearer match highlighting
- Include pasted text when searching session messages
- Match command palette entries by search aliases without changing their labels

## [3.1.0] - 2026-11-29

- Reply to one group member's message so only that member answers, with the quoted reply shown above your message
- Show each group reply beside its member's monogram with the model underneath and its own copy button
- Let routine runners edit files and run commands when their agent is set to Read & write
- Blur text fields when you click outside them, and give fields a subtle fill in dark mode
- Hide the usage meter in group chats, where each member spends its own context

## [3.0.0] - 2026-11-29

- Add group chat: put several models in one conversation, edit membership with notices in the transcript, and let members edit files or answer approvals from their owner
- Add routines to group chat with auto-reply and speaker headers that show each reply's model
- Keep group members read-only when you want, and checkpoint rounds that may edit
- Keep subagents within their task's access and out of search
- Finish Claude turns when only background processes or monitors remain
- Enable side chat and subagents for Antigravity with a read-only sandbox

## [2.8.1] - 2026-11-28

- Match Markdown file previews to the transcript's font and text-size settings
- Add selected source text to chat or start a side chat from the file editor's context menu
- Match text-field context menus to the app's menus and hide editing actions in read-only files
- Keep Cmd+C working on selected text after dismissing its context menu

## [2.8.0] - 2026-11-27

- Preview PDF and HTML files in the right panel, and CSV/TSV files as a table you can filter, sort, and navigate by keyboard
- Copy table rows or Markdown selections, add them to the composer as a sourced excerpt, or open them in a side chat that remembers the file they came from
- Return a file preview to the Files view with a notice when the file is moved or deleted
- Reveal the task's folder in Finder from the Files view's empty state

## [2.7.0] - 2026-11-26

- Add Antigravity CLI as a provider, with streamed reasoning and tool activity, permission requests, plan mode, model and thinking-level switching, and its skills in the slash command list
- Show Antigravity's 5-hour and weekly quota for the selected task's model group in the usage meter
- Restore tasks from Raku's earlier Antigravity integration

## [2.6.10] - 2026-11-24

- Fix No project tasks from before the rename to Raku missing from the sidebar while still showing in search
- Remove the leftover `~/.waku` link to `~/.raku` once saved task workspaces point at `~/.raku`

## [2.6.9] - 2026-11-22

- Show dialogs from Pi extensions (choices, confirmations, text input, and text editing) in Raku's question form, and let you dismiss them without stopping the turn
- Let Pi agents ask open-ended questions that you answer by typing

## [2.6.8] - 2026-11-21

- Fix trackpad scrolling inside inline terminals moving the transcript at the same time

## [2.6.7] - 2026-11-21

- Fix scheduled routine checks failing with "did not return valid JSON" when the reply quotes text with plain double quotes, common in Chinese replies

## [2.6.6] - 2026-11-20

- Show a slash command's argument hint inline after you type it, and show skills' argument hints in the command list
- Let Pi agents ask you questions with the same structured question form Claude and Codex use
- Fix a reply made up only of a follow-up question showing the raw follow-up block

## [2.6.5] - 2026-11-20

- Notify when an agent in the background needs your approval, has a question, or has a plan ready for review
- Ask before quitting while agents or background commands are still running, since quitting stops them

## [2.6.4] - 2026-11-20

- Fix the connection to the Raku daemon getting stuck after a session with many screenshots, which kept showing "Recent changes aren't saved yet" until Raku was restarted
- Fix reconnecting to the Raku daemon failing after many agent runs in one launch

## [2.6.3] - 2026-11-20

- Show Claude plan usage limits from each turn, so the 5-hour and weekly meters work when Claude Code signs in with a long-lived `CLAUDE_CODE_OAUTH_TOKEN`

## [2.6.2] - 2026-11-20

- Rename the file reveal action to Reveal in Finder on macOS
- Fill the whole row on hover and selection in the right-panel file tree, with file icons aligned to folder chevrons and larger names
- Remove the background fill from the Files and Review filter inputs
- Use sentence case for the Copy, Export, and Open in default app menu items
- Add space below the last task in the sidebar
- Set the header title and new-task heading in regular weight

## [2.6.1] - 2026-11-20

- Add weekly routine schedules, and set a routine's interval, time of day, or weekday in its own row of the routine dialog
- Fix long text in the routine, goal, and commit dialogs spilling over the controls below; the field now grows, then scrolls

## [2.6.0] - 2026-11-20

- Add scheduled session routines that run read-only background checks, optionally on a chosen subagent, and post to the session when there is new progress
- Show an hourglass for waiting task status so it is not confused with the routine alarm clock

## [2.5.14] - 2026-11-17

- Always show the project selector in the composer
- Remove the diff button from the header toolbar

## [2.5.13] - 2026-11-16

- Allow copying text selected in the right-panel Markdown preview
- Keep queued follow-up previews on one line so multi-line prompts stay inside the row
- Surface Pi's non-retryable and aborted turn errors in the transcript

## [2.5.12] - 2026-11-15

- Restore running tasks and saving automatically after a local daemon connection drops

## [2.5.11] - 2026-11-13

- Make the model picker in Side Chat and Text Generation scrollable
- Show only the OpenCode Zen and Go models enabled for the current workspace
- Keep Claude's pinned task list scoped to the current turn
- Keep the working status label's text steady while it shimmers

## [2.5.10] - 2026-11-13

- Add a configurable fallback font for characters the chosen font lacks, with Auto following the interface language
- Fix font discovery to list the installed families and show the effective font when a saved family is unavailable
- Render interface, Markdown, code, and terminal text at a consistent Regular weight
- Render dark text with native AppKit-style smoothing

## [2.5.9] - 2026-11-12

- Hide the Git section for folders that are not inside a repository
- Show follow-up decision cards only when a reply needs the user's input to continue

## [2.5.8] - 2026-11-12

- Show status icons for all active background tasks, including subagents

## [2.5.7] - 2026-11-12

- Add a Context inspector showing recorded context snapshots, tool catalogs, and subagent definitions
- Show recorded context usage when live counts are unavailable
- Enter plan mode with `/plan <prompt>` and send the text as the prompt

## [2.5.6] - 2026-11-12

- Run parallel subagent calls at the same time on Claude instead of one after another

## [2.5.5] - 2026-11-12

- Show prompt mentions as accent-coloured text instead of pills in the composer and transcript
- Shimmer the live status label instead of showing wave dots while the agent works

## [2.5.4] - 2026-11-12

- Show how long finished commands ran in the activity row
- Remove the duplicate Running indicator and the Completed badge on background commands
- Align expanded activity details with the row label

## [2.5.3] - 2026-11-12

- Open an agent's settings from its prompt pill
- Polish agent pills and fix spacing around inline pills in prompts
- Make the subagent model picker scrollable
- Center the subagent Steer input text vertically
- Fix working dots alignment and activity indicator shifts
- Align activity rows and expanded details to a shared text column

## [2.5.2] - 2026-11-12

- Add configurable subagents for Pi, Claude Code, and Codex, with provider and model choices in Settings
- Run subagents in the background, resume them, and open their reports from the transcript
- Launch subagents with @ references or /agent-name commands
- Keep composer commands and references as inline pills through drafts, history, editing, and copy/paste
- Find commands, prompts, and skills under /, and files, agents, and skills under @
- Simplify composer suggestions and hide the project chip when the sidebar already names the project
- Refine live activity disclosures and animate in-progress task list steps

## [2.5.1] - 2026-11-11

- Improve the task list to follow the transcript font size setting
- Shrink the code block header buttons

## [2.5.0] - 2026-11-11

- Add a pinned task list above the working row that Claude and Codex fill as they plan multi-step work
- Add follow-up cards under a reply that leaves you a decision, with one button per suggested answer
- Improve the working row to name the current action, such as "Running a command 12s", and keep it between tool calls
- Improve the live activity list to open beneath the working row instead of in its own transcript row
- Improve the working label to match the activity text, with internal actions and reasoning folded by default
- Remove plan-update rows from the transcript, including in sessions saved earlier

## [2.4.9] - 2026-11-10

- Fix the response footer disappearing for a frame when the pointer moves from a response to its footer
- Improve footer icon and label contrast in the light theme
- Fix Settings showing a focus ring on its first tab when opened with ⌘,
- Fix sidebar shortcut badges and remove buttons staying visible after a missed Cmd or Shift release

## [2.4.8] - 2026-11-10

- Add interface and transcript font preferences
- Add a Text Generation setting that gives thinking rows short generated headlines
- Pin the agent's task list above the composer as a checklist while a turn runs
- Filter the sidebar history by project
- Add a Shift-revealed trash button and Cmd-Backspace to remove sidebar sessions
- Show reads, edits, and tool calls as framed cards and bash commands as prompt lines
- Summarize turn work as plain rows such as "Ran 5 commands · 2 file reads"
- Describe Pi commands and thinking in activity rows
- Refine markdown typography with typographic punctuation, disc list markers, and softer link underlines
- Raise transcript font sizes by one pixel and set inline code smaller and in the prose color
- Render clickable inline code as a regular link
- Improve text rendering with lighter glyph smoothing and darker light-theme body text
- Make status, check, and code block icons bolder and keep thin icon strokes legible at small sizes
- Improve usage popover typography and contrast and standardize small interface text at 13pt
- Keep sidebar rows highlighted while their menu is open and lighten row hover
- Fire menu and autocomplete clicks on release instead of press
- Reduce disk writes while streaming by saving only changed transcript blocks
- Fix sidebar shortcut badges shifting status icons

## [2.4.7] - 2026-11-09

- Add model-specific reasoning levels for side chats, defaulting to Pi, DeepSeek, and Low
- Simplify side chat settings and wrap the read-only description
- Disable side chat submission when the input is empty or contains only whitespace

## [2.4.6] - 2026-11-07

- Add line counts to the Git popover's Review changes row
- Improve scrolling performance by using an opaque window and a solid sidebar instead of vibrancy

## [2.4.5] - 2026-11-07

- Improve the project picker by showing the finished dot beside the project title and No project's status icon beside its name
- Fix row controls losing the focus they take

## [2.4.4] - 2026-11-07

- Add Retry to a failed turn's response footer
- Hide the pinned No project row while searching projects and show its running state
- Fix the finished dot being hidden when a project has other busy tasks or a turn fails

## [2.4.3] - 2026-11-06

- Add Option-arrow session navigation in the sidebar
- Run /compact from the slash menu instead of a popover button
- Increase the header session title font size
- Fix Pi hanging on locally-handled commands like /curator

## [2.4.2] - 2026-11-06

- Show the finished dot on the No project row

## [2.4.1] - 2026-11-06

- Fix the app icon so macOS 26 draws it without the glass tile

## [2.4.0] - 2026-11-06

- Rename Waku to Raku, with a new app icon
- Move existing data from `~/.waku` and `Application Support/Waku` to the Raku locations on first launch, leaving links at the old paths so existing projects, worktrees, and sessions keep working

## [2.3.0] - 2026-11-06

- Add read-only side chats: ask a quick question about a task, or about quoted transcript text via right-click → Side chat, without adding turns to the conversation
- Show failed turns as an error reply with the provider's reason behind a Details disclosure
- Recall earlier prompts with up/down in an empty composer
- Add a control to turn off automatic backups
- Limit response hover to the content column so the side gutters no longer reveal the footer
- Remove the inset background from transcript code blocks

## [2.2.10] - 2026-11-06

- Let agents hand you a command as a runnable block: a Run button opens an inline terminal, and the agent resumes with the exit code and output when it finishes
- Move Plan mode into the commands list
- Add ⌘1–⌘9 shortcuts for sidebar sessions
- Add a search filter to the Files tree, and show it beside an empty editor pane by default
- Add image and SVG previews and file context actions to the right sidebar
- Add session deeplinks that paste as conversation attachments
- Open a file's diff from the changed-files card
- Notify when another project's turn finishes while Raku is frontmost, prefixed with the project name
- Steer Codex async question answers into the running turn instead of queuing them
- Replace the UI font size setting with a transcript font size (Small, Medium, Large)
- Restyle context menus after native macOS menus, and keep them anchored to the cursor
- Refresh the light palette, sidebar project selector, picker search fields, and icons
- Simplify the right sidebar and header controls, and remove the header app launcher
- Fix a maximized window reopening with a gap at the right and bottom, and show it already zoomed on launch

## [2.2.8] - 2026-11-05

- List skills under `$` in the composer, separate from `/` commands; a leading `/skill` typed from habit still runs the skill
- Remove sub-agent delegation, including the Settings → Agents page and the composer's `^` model trigger
- Fix long command argument hints pushing the description off the autocomplete row

## [2.2.7] - 2026-11-04

- Add plan mode for Claude and Codex tasks: the agent investigates and proposes a plan, then implements it once you approve, or revises it from your reply. Toggle it in the composer or with ⌘⇧P
- Name new Pi tasks automatically with a short title in the language of your first message
- Fix rewinding and editing earlier messages in Codex sessions with Codex 0.166 and later
- Show when Claude or Codex retries a request, switches models, or reports a warning, instead of an unexplained spinner
- Show Codex task checklists in the transcript when the plan tool is enabled in your Codex config
- Update built-in Claude and Codex model choices for first-run and offline use
- Simplify the task info popover and show clearer Git actions and repository status

## [2.2.6] - 2026-11-04

- Separate consecutive Codex messages with paragraph breaks so progress updates and final answers do not run together
- Hide OpenCode models disabled in the Console from Pi's model picker

## [2.2.5] - 2026-11-04

- Show OpenCode Go and Go Plus plan usage limits for Pi tasks using OpenCode Go models

## [2.2.4] - 2026-11-04

- Fix Codex questions never appearing, and answer or dismiss them from the question sheet
- Remove Antigravity CLI support

## [2.2.3] - 2026-11-04

- Replace the composer's Local/New worktree selector with a project chip that opens the sidebar's project picker
- Limit the composer's branch picker to switching between existing branches
- Align the traffic lights with the sidebar toggle and search icons, and tighten the sidebar project label spacing

## [2.2.2] - 2026-11-03

- Add a titlebar search button that opens task search (⌘K) over titles and message content, replacing the sidebar title filter
- Move New task to a compose button in the sidebar titlebar (⌘N) and widen the sidebar's minimum width to fit it
- Add ⌘P to open the sidebar project selector, and outline the selector like a text field
- Show shortcuts in the sidebar toggle, search, and New task tooltips
- Title untitled tasks "New task"

## [2.2.0] - 2026-11-03

- Add named sub-agents in Settings → Agents, listed under `^` with a model route and standing instructions
- Add an agents card beside the changed-files card that opens each subtask's transcript in the right panel
- Let Claude sessions delegate work to sub-agents without per-call prompts in Supervised mode
- Move the project selector to the top of the sidebar and add a task filter that searches titles as you type
- Replace the titlebar back/forward arrows and the New Task row with a New Task button (⌘[ and ⌘] still navigate)
- Show a dashed folder instead of an × for "No project"
- Fix line breaks in markdown table cells rendering as literal `<br>`

## [2.1.2] - 2026-11-03

- Add an error page with Retry when a browser page fails to load, and stop the toolbar from loading forever
- Fix renaming a task that has not been opened since launch deleting it
- Warn with a Retry banner when saving task changes fails, and retry automatically instead of losing edits
- Speed up sending messages in large repositories by seeding checkpoint snapshots from the worktree index
- Improve responsiveness and idle CPU use by writing app state off the UI thread and waiting on daemon sockets instead of polling

## [2.1.1] - 2026-11-03

- Restore automatic titles for new Claude Code sessions using Claude's native title generator
- Improve generated image sizing and previews, with context-menu actions to add images to chat, copy them, or reveal them in Finder
- Fold completed image-generation activity when its images already appear in the response
- Add transcript selections to chat from the context menu as text snippets
- Skip whitespace-only text between tool calls in streaming transcripts
- Fix startup after updating when saved preferences still reference Oh My Pi or OpenCode

## [2.1.0] - 2026-11-02

- Add transcript selections to chat from the context menu as text snippets
- Skip whitespace-only text between tool calls in streaming transcripts
- Fix startup after updating when saved preferences still reference Oh My Pi or OpenCode

## [2.0.3] - 2026-11-02

- Support native image generation and transcript previews, including Antigravity image generation subagents
- Make workspace file mentions clickable in transcripts
- Remember provider and model selections per project
- Generate session titles matching the prompt language and strip decorative leading icons
- Remove Oh My Pi, OpenCode, DeepSeek Harness, and Computer Use integrations to focus on core providers
- Fix shell environment capture when `noclobber` is enabled

## [2.0.2] - 2026-11-02

- Open files in their default app or reveal them in the file manager from the right sidebar
- Refresh context usage after Pi and Oh My Pi compaction and preserve accurate token counts
- Show a readable archived-history notice in compaction details and conversation exports

## [2.0.1] - 2026-11-01

- Fork and rewind Antigravity tasks at a selected turn, with new forks appearing above their source tasks in the sidebar
- Open text file attachments from the composer or conversation in the right detail panel
- Remove the usage dashboard from settings

## [2.0.0] - 2026-11-01

- Install signed updates directly from GitHub Releases using the install icon at the top of the sidebar, with native update flows on macOS, Linux, and Windows
- Add Antigravity CLI support alongside Claude Code, Codex CLI, DeepSeek, Oh My Pi, OpenCode, and Pi; retire the Kimi, Amp, Cursor, Fx, and Grok integrations
- Focus Raku on native desktop workflows with local agent sessions and storage; remove the web and mobile clients and remote daemon access
- Add native context compaction across providers, automatic task titles for Oh My Pi, and collapsible text snippet attachments for long pastes
- Pin tasks, see ongoing and unread completed tasks in the project picker, and browse session history grouped by date
- Export conversations as Markdown, copy task details from session menus, and restore daily backups with a clean relaunch
- Preview Mermaid diagrams natively, support CJK Markdown emphasis, and remember model picker favorites
- Show plan usage quotas in the usage panel (`⌘U` / `Ctrl+U`) for Oh My Pi tasks backed by OAuth or subscription providers such as Codex and Antigravity, scoped to the active model family and pinned account
- Fix cross-model subagent tool calls and OpenCode routing, accept long wait requests as bounded progress polls, keep cancelled tasks stopped, make retries start a new attempt, and report failed or timed-out groups accurately; code reviews use complete snapshots that are reclaimed when their parent task is deleted
- Show delegated subagents alongside background work under the info icon, with a live indicator and task controls; their details share the main agent's thinking, tool activity, and answer presentation with compact spacing, folded historical thinking, and stable scrolling
- Keep selected delegation models inline in the composer instead of duplicate pills, with one-step Backspace deletion and undo/redo; preserve model and channel selections across draft restoration and queued messages

## [0.1.20]

- Support the OpenCode 2.0 release, which now installs as `opencode`: OpenCode runs on its shared background service, OpenCode 2 beta and OpenCode 1 tasks continue as OpenCode tasks, and OpenCode's free models work in Raku tasks
- Fix rewinding or branching an OpenCode task after steering it mid-turn, which forked OpenCode's conversation at the wrong turn
- Fix OpenCode tasks going silent when the OpenCode service restarts; a turn it interrupted now continues in place once the service is back
- Fix Cursor model discovery and options so the pickers list every model the Cursor CLI advertises, with its reasoning effort, fast mode, and context window
- Show the release version in Claude model names, such as Opus 4.6 (1M context), in the model picker and composer
- Make the project picker searchable and scrollable, keeping long project lists reachable with the new-project and no-project actions pinned below
- Fix Pi sessions failing to start with "Could not initialize Pi" when Pi is slow to load extensions
- Keep long user messages compact: they scroll inside their bubble with edge fades instead of taking over the transcript

## [0.1.19]

- Render inline and block LaTeX math in Markdown, with a Copy Expression action and a setting to show the source
- Fix OpenCode 2 context usage to reflect the latest request instead of cumulative session totals, and cap the meter at 100%
- Clear model search when selecting a provider or Favorites tab
- Make loading spinners smoother with animations at up to 60 FPS

## [0.1.18]

- Fix Codex session forking
- Add OpenCode 2 support, add reasoning effort option for both OpenCode and OpenCode 2
- Fix memory usage for long-running sessions

## [0.1.17]

- Fix the OpenCode Resume list showing only sessions started outside a git checkout; it now lists sessions from every project
- Hold Claude's turn open while it waits on background work

## [0.1.16]

- Import and continue conversations started in agent CLIs with `/resume` or the command palette across every provider, in both Raku and Raku Web
- Linux: add signed in-app updates with clean relaunch and automatic rollback
- Copy Raku task IDs and agent CLI thread IDs from task info or the command palette
- Keep each response's actions and changed-file summary after its final tool activity
- Keep the selected task visible when navigating the sidebar
- Let nested transcript and command-output scrollers hand wheel gestures to the page only at their boundaries
- Keep multiline background-work titles on one line in summaries and panel headers

## [0.1.15]

- Codex thread goals: type /goal to set a persistent objective the task keeps pursuing — before or after the first message — with its autonomous pursuit streaming into the transcript, a status chip showing live budget or elapsed time, and a dialog to edit, pause, resume, or clear the goal (also in Raku Web)
- Discover provider-native slash commands and skills from installed agent CLIs, including multiline YAML descriptions
- Add reasoning effort selection for Grok
- Reconnect remote daemon sessions automatically after connection interruptions
- Fix Command/Ctrl+Enter steering after a provider response starts streaming
- Fix transcript file links on Windows
- Fix OpenCode dropping the first streamed event and hanging during cancellation on Windows

## [0.1.14]

- Group sidebar tasks by project or update date, order them newest or oldest first, and collapse sections
- Find in page: Search the full transcript by keywords using cmd-f or ctrl-f
- Switch between recent tasks with Ctrl+Tab and Ctrl+Shift+Tab
- Carry the current access mode into new tasks and remember it between launches
- Fix OpenCode access-mode permissions and restore pending permission prompts when resuming sessions
- Show Codex file reads, listings, and searches as file activity instead of raw commands
- Keep long panel and background-work titles on one truncated line
- Increase the minimum UI text size for better legibility

## [0.1.13]

- Add Vercel Fx support
- Support DeepSeek Harness 0.1.1 without opening its web UI
- Collapse earlier activity groups when a running turn moves on to newer transcript output

## [0.1.12]

- Invoke Codex, Pi, and Oh My Pi skills with their native syntax
- Stream live output from Claude background tasks
- Steer the oldest queued follow-up with Command/Ctrl+Enter in an empty composer
- Fix model and reasoning option selection for Cursor
- Fix npm-installed provider detection on Windows
- Fix daemon terminal sessions hanging during shutdown
- Exclude copied history from forked Codex sessions from usage totals
- Keep separate Codex reasoning sections on separate lines

## [0.1.11]

- Highlight Markdown in the file editor, and toggle between source and a rendered preview
- Add UI and code font size settings
- macOS: Add "Open in.." button to open project folder in selected application

## [0.1.10]

- Add Kimi Code support
- Add Oh My Pi support
- Fix markdown table rendering

## [0.1.8]

- Fix `PATH` resolution on Windows

## [0.1.4]

- Fix text selection in diff view

## [0.1.3]

- Pin Codex and Claude commit message generation to cheap models: gpt-5.6-luna and claude-4.5-haiku
- Animate sidebars
- Render provider file edits as inline diffs in the transcript
- Fix claude task title generation

## [0.1.2]

- Fix regression: user bubble should fit its content width

## [0.1.1]

- Give nested Markdown the full message width
- Cap composer height and scroll overflow with an overlay scrollbar
- Keep drag-selecting text past the input bounds
- Fix char boundary panic when sliding the live reasoning window

## [0.1.0]

- Add standalone Raku daemon and browser client
- Add Linux support (X11 and Wayland, you need to build from source for now)
- Answer agent questions directly in the composer
- Redesign queued follow-ups as composer cards with per-message steering
- Add DeepSeek agent preset selection (Standard, Code, Minimal, and Creator)
- Add Claude context window and ultracode effort options
- Add /fast command to toggle fast mode for Codex
- Show the latest activity in live transcript headers
- Add soft wrapping and keyboard copy feedback
- Add terminal overlay scrollbar and measure cell width from the font
- Restore window position, size, and display across launches
- Contain wheel scrolling in activity and command output viewports
- Smooth streaming markdown and reduce CPU usage while streaming

## [0.0.13]

- Add DeepSeek Harness provider
- Render user message as Markdown and linkify bare URLs
- Share one resident OpenCode serve per workspace across sessions

## [0.0.12]

- Inherit the login-shell environment for provider commands
- Fix model traits across provider switches
- Keep branch change counts current and include untracked files
- Normalize SIGCHLD for provider children
- Fix Grok model discovery

## [0.0.11]

- Fix provider detection for CLIs installed through shell PATH managers such as
  nvm and fnm
- Show models registered by Pi extensions
- Fix the model picker closing when entering a space in search
- Fix duplicate transcript history when resuming ACP sessions

## [0.0.10]

- Fix crash in due to IME composition
- Fix typo

## [0.0.9]

- Add OpenCode Go support in usage popover
- Fix app icon
- Fix Cursor model detection

## [0.0.8]

- Initial release
