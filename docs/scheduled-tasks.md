# Scheduled tasks

A scheduled task runs a prompt on a schedule and posts the result into its own
session. The UI calls the feature **Scheduled**; the code calls each one an
*automation*. It replaced routines, which were checks attached to an existing
task or group chat.

- **Scheduler, runs, and delivery:** [automations.rs](../src/app/automations.rs)
- **Create and edit dialog:** [automation_dialog.rs](../src/app/automation_dialog.rs)
- **Stored data:** `SessionAutomation` in [model.rs](../crates/raku-protocol/src/model.rs)

Creating a scheduled task creates a projectless workspace and a session. The
schedule, prompt, provider, model, reasoning effort, delivery, and access are
stored on that session.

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

Changing anything except the schedule, or deleting the session, cancels a run
in progress. Quitting Raku closes its provider runtime.

## Access

Nobody watches a run, so a mode that asks for approval would only make it fail.
`AutomationAccess` picks the mode from the task's setting and its provider:

- **Read-only** (default): the read-only tool policy, with a 3-minute limit.
  The run can read files and the web.
- **Read & write:** the widest mode the provider supports out of Full access,
  Auto, and Auto-accept edits, with a 10-minute limit. The run can use commands
  and change files. It launches as a child runtime, so it gets no question,
  title, or delegation tools. If the provider supports none of these modes, the
  run is read-only and the dialog says so.

Permission requests are declined automatically, and a read & write prompt tells
the agent to report them instead of retrying. A run fails if a request has no
option to decline, or if the agent asks a question or proposes a plan.

To run a CLI every day, choose Read & write and a daily schedule, and name the
command in the prompt, for example: "Run `my-cli sync` and post a short summary
of its output."

## Failures

Three failed runs in a row pause the task. Resuming or editing it resets the
count. A missing provider CLI counts as a failure once provider detection has
finished.
