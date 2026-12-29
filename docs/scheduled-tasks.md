# Scheduled tasks

A scheduled task runs a prompt on a schedule and posts the result into its own
session. The UI calls the feature **Scheduled**; the code calls each one an
*automation*. It replaced routines, which were checks attached to an existing
task or group chat.

- **Scheduler, runs, and delivery:** [automations.rs](../src/app/automations.rs)
- **Create and edit dialog:** [automation_dialog.rs](../src/app/automation_dialog.rs)
- **Stored data:** `SessionAutomation` in [model.rs](../crates/raku-protocol/src/model.rs)

Creating a scheduled task creates a session, in the chosen project or, with
"No project", in a new projectless workspace. The schedule, prompt, provider,
model, reasoning effort, delivery, and access are stored on that session.

## Project

A task in a project runs in that project's folder, so its `AGENTS.md`, skills,
and scripts apply as they do in any other task there. It is still listed under
Scheduled only, never among the project's own tasks. Its row there names the
project.

Editing the project moves the task as
[session_move.rs](../src/app/session_move.rs) moves any other: the session keeps
its conversation, and its files stay behind. The move cancels a run in
progress, deletes the subagents of the last run, and clears the stored
snapshot. It is refused while the user has a turn running in the session or
unsaved files open. A refused move leaves the run alone, and the other edits are
saved anyway. A task in a project cannot go back to "No project".

Removing a project from Raku cancels the runs of its scheduled tasks and pauses
them. They stay under
Scheduled, where one can be moved to another project or resumed.

## Schedule

A task runs every N minutes (at least 1), daily at a local time, or weekly on a
given day and local time.

The scheduler lives in the app and wakes every 5 seconds, so tasks run only
while Raku is open. Runs missed during sleep or while Raku was closed become
one run. The scheduler starts nothing new while two runs are active across all
tasks; **Run now** ignores that limit.

If the session is busy with a turn when a run is due, the run is put off for 30
seconds at a time.

## Runs

Each run starts a fresh, isolated runtime in the task's workspace. It does not
see the session's conversation. It gets the prompt, the current time, the
previous run's time, and a language to reply in when the prompt does not name
one.

Delivery decides what is asked for and what is posted:

- **Post every run** (default): the reply is posted after every run.
- **Only when changed:** the run also gets the previous snapshot, and answers
  with `<has_update>`, `<summary>`, `<message>`, and `<snapshot>` tags. Raku
  stores the new snapshot, and posts the message only when `has_update` is
  true. Changing the prompt or the delivery clears the stored snapshot.

A result waits until the session is idle before it is posted. When you next
write in the session, results posted since the last turn are added to your
prompt as hidden context, up to about 8,000 characters. Slash commands are sent
without it.

Changing the prompt, delivery, provider, model, reasoning effort, or access,
moving the task to another project, or deleting the session cancels a run in
progress. Quitting Raku closes its provider runtime, and with the app go the
tabs the run opened, but a simulator it booted stays on.

A run is stopped after 10 minutes if it is read-only and after 30 if it may act.
That covers the whole run, including the wait for its subagents. The limit is not
a setting: it only has to end a run that hangs, as such a run holds up the
task's next ones and one of the two scheduler slots.

## Progress and past runs

Only a run's result reaches the session, so the task shows separately what a run
did ([run_progress.rs](../src/app/run_progress.rs)): every step, with the time
it started and how long it took.

- **While a run is going** a card follows its steps and names its phase. It has
  a button for the tabs the run opened if the panel is closed. The card stands
  under the prompt on the page of a task without results, and above the composer
  otherwise.
- **After it ended** the card is gone. The "Scheduled run" label above a posted
  result pops up the steps of the run behind it (`announced_run`). On the page
  of a task without results, "Last run" does the same. A run that failed or
  found nothing new has no label in a session that already has results.

The run's thread keeps the steps (`RunLog`) and prepares their labels. It hands
the UI only the latest state, when something changed and at most every 120 ms,
through `RunProgressSlot`, which the event pump reads.

When the run ends, its steps are saved with its `AutomationRunRecord`: a label,
the times, and the outcome, but not what a step returned. A task keeps its last
12 runs. As they are loaded with the list of sessions, the oldest runs lose
their steps once all of them have more than 1,000; the latest keeps all of its
own. A run that is cancelled leaves no record.

## Access

Nobody watches a run, so a mode that asks for approval would only make it fail.
`AutomationAccess` picks the mode from the task's setting and its provider:

- **Read-only** (default): the read-only tool policy. The run can read files and
  the web.
- **Read & write:** the widest mode the provider supports out of Full access,
  Auto, and Auto-accept edits. The run can use commands and change files. It
  launches as a child runtime (`SubagentLaunch::scheduled`, which also names the
  task's project for the History tool), so it gets no question or title tools,
  but it can use [subagents](#subagents) and
  [the browser, terminal, and simulator](#browser-terminal-and-simulator), and
  [send work to other projects](#sending-to-other-projects). If the provider
  supports none of these modes, the run is read-only and the dialog says so.

Permission requests are declined automatically, and a read & write prompt tells
the agent to report them instead of retrying. A run fails if a request has no
option to decline, or if the agent asks a question or proposes a plan.

To run a CLI every day, choose Read & write and a daily schedule, and name the
command in the prompt, for example: "Run `my-cli sync` and post a short summary
of its output."

## Browser, terminal, and simulator

A read & write run gets the same panel tools as an ordinary session. The code
calls them host tools: [host_tools.rs](../src/app/host_tools.rs). Their calls
arrive under the run's id, as subagent calls do, and `resolve_caller_context`
maps it to the task's panel with the provider and access mode the run started
with. What differs for a run:

- **Tabs** open in the task's session, always in the background, even if the
  agent asks to show them. The [run card](#progress-and-past-runs) opens the panel on
  them. Tabs of the session's own chat stay hidden from the
  run. It can use a tab the user shared with the task, as far as it is shared.
- **Browser data.** Each run starts with an empty browser, so it is not signed
  in anywhere.
- **Approvals.** An action that would ask the user is declined at once
  (`enqueue_host_tool_approval`). In Full access that is mostly typing in a
  terminal the user shared.
- **End of the run.** However a run ends while Raku is open,
  `end_run_host_tools` drops the calls still waiting, closes the tabs the run
  opened, and shuts down the simulators it booted, unless another tab shows
  them. A server started in such a terminal stops with it.

## Sending to other projects

A read & write run can use `send_to_project` once
(`HostToolsState::runs_that_sent`), so that a task cannot fill a project with
sessions. Only Full access allows it, as any other mode would have to ask. The
new session keeps going when the run ends. Like every session an agent started,
it cannot send on until the user writes in it.

## Subagents

A read & write run gets the `subagent` tool, with the agents from
Settings → Subagents. See [subagents.md](subagents.md) for how they work. What
differs for a run:

- **Routing.** The daemon sends a run's calls to the app under the run's own id
  (`InFlightAutomationRun::run_id`), not the session's. `Raku::delegator` maps
  that id to the task, and answers go back to it. The child belongs to the
  task's session and starts from the settings the run started with.
- **Background reports.** A run has no turn to steer a report into. When its
  model finishes while reports are owed, the run waits for all of them, then
  sends them as one prompt (`RunReports`). Only the reply after that is posted.
- **Approvals.** A child's permission requests are declined like the run's own,
  and it gets no browser, terminal, or simulator tools, as no subagent does.
- **End of the run.** When a run finishes, fails, times out, or is cancelled,
  the subagents still working for it are stopped. One that is still starting is
  closed as soon as it is up, before it gets its prompt.
- **Cleanup.** A run's subagents can be opened from the work menu until the task
  runs again, which deletes them.

## Failures

A run fails if its agent reports a failed turn, exits, or runs out of time, even
if it had already written part of a reply. That part is not posted.

Three failed runs in a row pause the task. Resuming or editing it resets the
count. A missing provider CLI counts as a failure once provider detection has
finished.
