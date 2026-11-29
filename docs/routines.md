# Routines

A routine is a recurring check attached to a task (or group chat). The
scheduler lives in the app ([routines.rs](../src/app/routines.rs)), wakes every
15 seconds, and runs at most two checks at once, so routines only fire while
Raku is open; runs missed during sleep or while the app was closed coalesce
into one.

Each check starts a fresh, isolated runtime on the routine's runner agent. It
sees only the prompt ("What to monitor"), the previous snapshot, and the time,
and answers in the tagged `<has_update>`/`<summary>`/`<message>`/`<snapshot>`
format. Only an update reaches the transcript, unless the prompt asks for a
message every time.

## Access

The runner agent decides what a check may do, not the task the routine sits
on. Nobody watches a check, so a supervised mode would only make it fail
(`RoutineAccess` in [routines.rs](../src/app/routines.rs)):

- **Read-only agent** (for example the built-in `explore`), or no agent:
  read-only execution policy. It can read files and search or fetch the web,
  with a 3-minute limit.
- **Read & write agent** (for example `general`): the widest mode its
  provider supports that never asks (Full access, else Auto, else
  Auto-accept edits). It can run the CLIs the prompt names and change files,
  with a 10-minute limit. It launches as a child runtime, so it gets no
  question, title, or delegation tools.
- **Group chat**: the group's own locks still apply. Only the writer
  member acts, and only while the group allows edits. Any other runner
  stays read-only, so a routine never becomes a second writer.

Every permission request a check raises is declined automatically, and the
prompt tells the agent to report it rather than retry. The routine dialog
shows what the chosen runner may do, and why, under its runner row.

To run a CLI daily, pick a read & write runner, choose a daily schedule, and
say it in the prompt, for example: "Run `my-cli sync` and post a short
summary of its output every time."
