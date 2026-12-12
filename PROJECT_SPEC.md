# Project specification

Garage CLI is an agentic workflow execution engine. It stores tasks in SQLite, reads multi-step
workflow definitions from TOML, resolves step dependencies, and executes each step with its
executor: Claude Code in non-interactive mode or a system command. A step without an executor only
groups its dependencies.

## Architecture

The system has four parts:

- **Storage** — SQLite-backed persistence for projects and tasks. Tracks task status, target step,
  passed steps, and properties. Exposed as a Rust library.
- **Workflow engine** — parses TOML workflow configuration into a validated model of steps, their
  executors (`claude` with its prompt, model and effort, or `cmd` with its command), dependencies,
  queues, and default task properties. Renders step prompts and commands as `minijinja` templates
  with task properties as variables.
- **Runner** — polls storage for active tasks that are ready to run, resolves the next step for
  each task using the workflow, renders and executes step prompts and commands via the executor,
  and writes results back to storage. Runs up to N tasks concurrently, each in its own Claude or
  command process. Holds in-memory locks on the execution queues of running steps and postpones
  tasks that cannot start yet. Receives storage configuration and stop/reload events as explicit
  parameters from the CLI.
- **CLI** — single `garage` binary that exposes the runner as the `run` subcommand and storage
  operations as `projects` and `tasks` subcommands. Reads all environment variables and owns
  keyboard/terminal handling (raw mode, stdin reading, double-Esc and standalone `r` detection),
  passing configuration structs and an event source to libraries.

## Applications and libraries

#### Garage CLI

The single `garage` binary exposes the runner as the `run` subcommand and storage operations as
`projects` and `tasks` subcommands. It reads all environment variables (`GARAGE_DB_URL`,
`GARAGE_DB_MAX_CONNECTIONS`, `GARAGE_RUNNER_INTERVAL`, `GARAGE_RUNNER_CONCURRENCY`), constructs
configuration structs, and passes them to libraries. It owns keyboard/terminal handling: switching
to raw mode via `rustix::termios`, reading stdin on a dedicated thread, detecting double-Esc
(standalone Esc bytes not part of escape sequences, pressed twice within a window) and standalone
`r` presses. `SIGHUP` is not used because closing the terminal sends it to both the server and the
running Claude. The `r` key follows the same detection as `Esc`: a standalone byte is a press, but
the same byte inside an escape sequence (e.g. `Alt+r`) is not. It combines keyboard events with
Unix signal listeners into an `EventSource` implementation that it passes to the runner.

Binary: `garage` (crate: `garage-cli`)

#### Garage runner

The runner polls the storage for active tasks that are ready to run and runs them concurrently,
oldest first. It receives a `StorageConfig` and an `EventSource` from the CLI — it does not read
environment variables, handle signals, or interact with the terminal.

- The runner picks only `ACTIVE` tasks whose `next_process_at` is not later than the current time
  (see Processing delay).
- Up to N tasks run simultaneously (concurrency is set by the CLI), each in its own Claude or
  command process. A `cmd` step takes a slot like a `claude` step. The single polling loop
  dispatches tasks and waits for a free slot when all slots are taken. A task that is already
  running is skipped. A postponed task does not take a slot; the slot stays free for other ready
  tasks.
- For a task it runs the next step towards the task's target step (see Target step and
  dependencies). Before the step starts, the task passes the start checks (see Start checks). The
  step runs with its executor (see Step execution): a `claude` step renders its prompt with the
  task properties and runs Claude in the project directory; a `cmd` step renders its command and
  runs it in the project directory; a grouping step runs nothing and passes at once.
- After a step finishes, the runner saves the result in a single transaction: it reads the current
  task, checks whether it is still `ACTIVE`, decides the new state from the fresh data, and writes
  only status and passed steps. Target step, properties, name, and project are never written by the
  runner, so changes made to them during a step are preserved.
- On success the step is added to the task's current passed steps. When the finished step equals the
  task's current target step, the task becomes `FINISHED`; otherwise it stays `ACTIVE`. On failure
  of a `claude` step the task becomes `DRAFT`; on failure of a `cmd` step it becomes `CANCELLED`
  (see Step execution). A failed start check that makes the task `DRAFT` does so for every step. On
  interruption the task is left unchanged.
- If the task is no longer `ACTIVE` when the result is saved, the result is discarded and the task
  is left as it is.
- If running a step crashes, the runner reads the fresh task and sets it to `DRAFT` only if it is
  still `ACTIVE`, using the same transactional approach. The task is not run again until the server
  restarts.
- Stop and reload events arrive through the injected `EventSource` trait. The CLI implements this
  trait by combining Unix signal listeners (SIGINT, SIGTERM for cancel; SIGUSR1 for reload) with
  keyboard input (double-Esc for graceful stop; standalone `r` for reload).
- Cancel events stop all running Claude and command processes by sending them the received signal
  (`SIGINT` or `SIGTERM`). For a `cmd` step the signal reaches only the shell started by Garage,
  not the processes the command starts. The tasks stay `ACTIVE`. The queue locks of the
  interrupted steps are released when the steps end.
- Graceful stop starts no new steps, so it takes no new queue locks, and stops the server after all
  running steps finish and their results are saved.
- Reload reads and validates the workflow file specified by `--workflow`. On success the in-memory
  workflow is replaced and the server logs `workflow '<path>' loaded`. On failure the errors are
  logged and the current workflow is kept. A running step finishes with the workflow it started
  with; the new workflow, including its default properties and step queues, applies only to
  subsequent task picks, also for further steps of already active tasks. A running step keeps the
  queue locks it took. When the server is idle, a successful reload makes it check for tasks right
  away instead of waiting the remaining poll interval; a failed reload does not.

Library: `garage-runner`

##### Target step and dependencies

- `target_step` is the step the task has to reach. `passed_steps` lists the steps the task has
  completed.
- Before the target step, its dependencies run depth first in their declared order, each once.
  E.g. `write_code` with dependencies `["write_prd", "setup_environment"]`, where `write_prd`
  depends on `["create_worktree", "checkout_branch"]`, runs `create_worktree`, `checkout_branch`,
  `write_prd`, `setup_environment` and then `write_code`.
- Passed dependencies are skipped. The target step always runs.
- Dependency order is the same for every kind of step: a grouping step runs its dependencies like
  any step and is skipped when it has already passed as a dependency.

##### Start checks

When a task is picked for a `claude` or `cmd` step, the runner checks it in this order and stops at
the first failure:

1. For a `claude` step, resolve the task overrides and worktree, and render the step prompt. For a
   `cmd` step, render the command. Then render the step queue names (see Execution queues). A
   failure makes the task `DRAFT`.
2. Check the project directory: it must exist and be a directory. If it does not exist, is not a
   directory, or cannot be accessed, the task is postponed. This applies to every step, with or
   without queues.
3. Lock the step queues. If a lock fails, the task is postponed.

A task that fails a check does not start the step and takes no queue locks. If the project
directory disappears after the check, when the process is started, the step fails: the task becomes
`DRAFT` for a `claude` step and `CANCELLED` for a `cmd` step.

A grouping step has no start checks: it renders nothing, does not check the project directory,
takes no queue locks and is never postponed.

##### Execution queues

A workflow step can list execution queues (see Garage workflow). Steps that share a queue never run
at the same time.

- Each `queues` entry is rendered as a `minijinja` template with the same variables as the step
  prompt (see Template for prompts). A missing variable makes the task `DRAFT`. An entry that
  renders to a blank string (empty or whitespace only) makes the task `DRAFT` with an error naming
  the step and the entry.
- Rendered names are compared exactly (case-sensitive, not trimmed). Entries that render to the same
  name count as one queue.
- Before a step starts, the task locks all the step's rendered queues in ascending sorted order of
  their names. Locking is all-or-nothing: if any queue is already locked, the task releases every
  lock it took for this attempt, does not start the step, does not wait for the queue, and is
  postponed.
- A queue holds at most one lock at a time. A step with no queues takes no locks and is never
  postponed because of queues. A grouping step may list queues, but they are ignored: it renders
  and locks none.
- Locks live only in the memory of the running server and are never stored. After a restart every
  queue is free.
- A step holds its locks until it ends: success, failure, interruption, or crash. The locks are
  released after the step result has been saved, discarded, or has failed to save, so a queue never
  stays locked after its step ends.
- Locks are per step. Between two steps of the same task, another task may take the queue.

##### Processing delay

- Each task has a `next_process_at` time. A new task gets its creation time.
- A task is postponed when its project directory cannot be found or a queue lock fails (see Start
  checks), or when the command of a `cmd` step is killed by a signal Garage did not send (see Step
  execution). The runner then sets its `next_process_at` to now + 30 seconds and changes nothing
  else: the task stays `ACTIVE`, and status, passed steps, target step, properties, name, and
  project are kept.
- A postponed task is picked again at the first poll at or after its `next_process_at` and runs the
  start checks again. A task postponed after a killed command runs the same step again.
- `next_process_at` is never set from the CLI. `tasks update` and `tasks set-property` keep it, also
  when `tasks update` changes the status: a postponed task set to `DRAFT` and back to `ACTIVE` still
  waits until its `next_process_at`.

##### Task properties

Each task carries free-form JSON properties. Workflow authors use them as prompt template variables
(see Template for prompts), and they hold the task overrides and the `git_worktree` key. The
workflow can set default properties for all tasks (see Default properties).

- `tasks add --properties` sets the initial properties; `tasks update --properties` replaces the
  whole object.
- `tasks set-property` sets one property as a string and keeps all other keys at every level,
  creating the properties object if the task has none. A dot in `--key` separates nested object
  keys: `--key a.b.c` sets key `c` inside object `b` inside object `a`. Missing objects on the path
  are created; an existing final key is replaced, whatever its value.
- `set-property` fails and leaves the task unchanged if a value on the path (other than the final
  key) exists and is not a JSON object, e.g. `{"specs": "x"}` for `--key specs.proposal_path`.
- A key with an empty part (`.specs`, `specs.`, `specs..path`, or an empty key) is a usage error. A
  dot cannot be part of a key name set via `set-property`.
- The top-level `garage` key is reserved for Garage. `set-property` with a key whose first part is
  `garage` (`garage`, `garage.key`) fails, and `--properties` with a top-level `garage` key fails
  without creating or changing the task. `garage` as a nested key (e.g. `{"a": {"garage": 1}}`) is
  an ordinary property.
- Properties stored before these rules are kept as is: a stored top-level `garage` key stays in the
  properties but is ignored for templates, and a flat key containing dots (e.g.
  `"specs.proposal_path"`) stays a single top-level key that `set-property` keeps.

##### Task overrides

The task properties can override the model and effort of the `claude` steps. Overrides do not apply
to `cmd` and grouping steps: they neither change the command nor make the task `DRAFT` when such a
step runs.

- `model` and `effort` top-level keys apply to every `claude` step of the task.
- `model` and `effort` under a step name apply only to that step, e.g.
  `{"prd": {"model": "claude-fable-5-1"}}`. They take priority over the top-level keys.
- The model of a `claude` step is resolved with this priority, highest first: task property
  `<step>.model`, task property `model`, the step's `model` in `[steps.claude]`, `model` in the
  workflow `[properties]`, the built-in default `claude-opus-5-5`. The effort is resolved the same
  way, with the built-in default `xhigh`. Model and effort are resolved independently.
- A `model` override is any non-blank string, including models Garage does not know (e.g.
  `claude-opus-6-0`, `opus`). When a `claude` step runs, a blank or non-string `model` override
  makes the task `DRAFT` with an error naming the override key (`model` or `<step>.model`).
- When a `claude` step runs, an unknown effort override makes the task `DRAFT`.

##### Git worktree

The `git_worktree` top-level key of the task properties names a git worktree for Claude to create
and work in (`claude -w <git_worktree>`). An invalid name makes the task `DRAFT` when a `claude`
step runs. A `cmd` step ignores `git_worktree`: it runs in the project directory, and an invalid
name does not make the task `DRAFT`. `git_worktree` stays a template variable for every step.

##### Logging

The server logs task lifecycle and step lifecycle lines. `<task>` is `task <id> '<name>'` or
`task <id>` when the task has no name. `<outcome>` is the result of the step: `success`,
`exit code <n>`, `signal <n>`, `unknown exit status`, `interrupted`, or the error text.

- Task run starts: `<task>: started, target step '<target>'`.
- Step starts: `<task>: step '<step>' started`.
- Step finishes, result saved: `<task>: step '<step>' finished: <outcome>`.
- Step crashes: `<task>: step '<step>' crashed`.
- Step finishes, result discarded: `<task>: step '<step>' finished: <outcome>, task changed during
  the run, result discarded`.
- Step finishes, result cannot be saved: `<task>: step '<step>' finished: <outcome>, failed to save
  the result after <n> attempts: <error>`.
- Save retry: `<task>: step '<step>' finished: <outcome>, failed to save (attempt <i>/<n>):
  <error>`.
- Claude output header: `<task>: step '<step>' claude output`.
- Command output header: `<task>: step '<step>' cmd output`.
- Target step passed: `<task>: finished, now FINISHED: target step '<target>' passed`.
- Step failed: `<task>: finished, now DRAFT: step '<step>' failed` (a `claude` step, or a failed
  start check of any step).
- Command failed: `<task>: finished, now CANCELLED: step '<step>' failed`.
- Step crashed: `<task>: finished, now DRAFT: step '<step>' crashed`.
- Status changed during the run: `<task>: finished, now <STATUS>: status changed during step
  '<step>'`.
- Server stopped during the step: `<task>: stopped, still ACTIVE: step '<step>' interrupted`.
- Command killed by a signal Garage did not send: `<task>: stopped, still ACTIVE: step '<step>'
  killed by a signal, postponed`.

A postponement is not logged. It does not start a task run and does not end one: no task start line
and no step start line are logged for the postponed attempt. They are logged when the step actually
starts after the start checks pass.

A grouping step logs the usual step start line and `step '<step>' finished: success`, without an
output header.

A task run starts when the server begins the first step of a task and ends when the target step
passes, a step fails or crashes, the task status changes during a step, the server stops during a
step, or a command is killed by a signal. A dependency that passes, including a grouping step, does
not end the run; the next step continues the same run without
a new task start line. After a restart, the first step of an active task begins a new run. A
discarded result or a result that cannot be saved does not end the run.

##### Step execution

Each step has at most one executor: `claude` or `cmd` (see Garage workflow). A step without an
executor is a grouping step.

**`claude` step.** The server renders the step's prompt template via `minijinja` with the task
properties merged with the workflow default properties as template variables (see Template for
prompts) and passes the result to the executor. The executor runs Claude Code in non-interactive
mode with `auto` permission mode in the project directory, using the model and effort resolved for
the step (see Task overrides) and the task's `git_worktree` (see Git worktree). The model is passed
to Claude Code exactly as written (no case change, trimming, or aliasing); Claude Code, not Garage,
decides whether it exists. A step whose model Claude Code rejects fails like any other failed step.
Exit code 0 is success; any other outcome fails the step and makes the task `DRAFT`. Its output is
printed after the step under the Claude output header.

**`cmd` step.** The server renders the `cmd` template with the same variables as a Claude prompt.
Rendered values are inserted as they are, without shell escaping. The executor runs the rendered
command through the system shell (`/bin/sh -c <command>`), so shell syntax and the server's
environment variables work: `echo "Hello, \"$ENV_GREETING\"!"` prints the value of `ENV_GREETING`.
The command runs with the project directory as its working directory, so
`cmd = "./scripts/greeting.sh"` runs `<project directory>/scripts/greeting.sh`. It gets no input on
stdin. Task overrides and `git_worktree` are ignored. After the command ends, its stdout is printed
to the server stdout and its stderr to the server stderr, under the command output header; nothing
is printed when both are empty. Output is not streamed while the command runs.

- Exit code 0 is success: the step passes as described in Garage runner.
- A non-zero exit code, an unknown exit status, or a failure to start the command (including a
  project directory that disappeared after the start checks) makes the task `CANCELLED`, keeping
  its passed steps.
- A command killed by a signal Garage did not send leaves the task unchanged and postpones it by
  30 seconds (see Processing delay); the same step runs again later.
- A cancel event stops the command and leaves the task `ACTIVE` (interrupted); a graceful stop waits
  for the command to finish and saves its result. A crash makes the task `DRAFT`, as for a
  `claude` step. The result is saved with the same transactional rules as a `claude` step.

**Grouping step.** When the runner reaches a grouping step, all its dependencies have passed. The
step completes at once without starting any process: it is added to the passed steps, and the task
becomes `FINISHED` if it is the target step, otherwise it stays `ACTIVE`.

##### CLI

- `garage run --workflow ?`
    - `workflow` - (opt default `garage_workflow.toml`)
- `garage projects get --id ?`
    - `id` - (opt) get a single project by its ID
- `garage projects add --name ? --directory ?`
    - `name` - (opt) name of the project
    - `directory` - (required) directory of the project
- `garage tasks get --project_id ? --id ?`
    - `project_id` - (opt) filter tasks by project_id
    - `id` - (opt) get a single task by its ID
- `garage tasks add --project_id ? --name ? --target_step ? --properties {}`
    - `project_id` - (required) id of the project
    - `name` - (opt) name of the task
    - `target_step` - (opt) target step of the task
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `properties` - (opt) task properties, must not have a top-level `garage` key
-
`garage tasks update --id ? --project_id ? --name ? --target_step ? --passed_steps [] --properties {}`
    - `id` - (required) update task by its ID
    - `project_id` - (opt) update task project if present
    - `name` - (opt) update task name if present
    - `target_step` - (opt) update task target step if present
    - `passed_steps` - (opt) replace task passed steps with a JSON array of step names if present
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `properties` - (opt) replace task properties if present, must not have a top-level `garage`
      key
- `garage tasks set-property --id ? --key ? ?` - sets one task property, keeping the others
    - `id` - (required) update task by its ID
    - `key` - (required) key of the property, dots separate nested object keys (e.g.
      `specs.proposal_path`), the first part must not be `garage`
    - last positional argument - (required) value of the property, stored as a string

Task output (`tasks get`, `tasks add`, `tasks update`, `tasks set-property`) shows the task
properties in the `properties` field. It shows only the task's own properties, without the workflow
default properties. It shows `next_process_at` as a Unix timestamp in seconds, like `created_at`.

##### Environment variables

All environment variables are read by `garage-cli` and passed to libraries as configuration structs.

- `GARAGE_DB_URL` - (default `sqlite://garage.db`) sqlite db url.
- `GARAGE_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.
- `GARAGE_RUNNER_INTERVAL` - (default `10`) interval of polling tasks in seconds.
- `GARAGE_RUNNER_CONCURRENCY` - (default `5`) maximum number of tasks to run simultaneously.

#### Garage executor

Runs a step process in a given directory and returns its stdout, stderr and exit status. A cancel
handle sends `SIGINT` or `SIGTERM` to the started process.

- Claude request: runs Claude Code in non-interactive mode in `auto` permission mode with the
  model, effort and optional worktree, and passes the prompt on stdin.
- Command request: runs `/bin/sh -c <command>` with stdin closed, inheriting the environment.

Library: `garage-executor`

#### Garage workflow

Receives workflow TOML configuration and returns parsed and valid model.

Library: `garage-workflow`

Input: TOML config of the workflow\
Output: Workflow model

The workflow file has `[[steps]]` and an optional `[properties]` block. Each step names its
executor in its own block, `[steps.claude]` or `[steps.cmd]`; a step with neither block is a
grouping step.

```toml
[[steps]]
name = "implement_prd"
dependencies = ["prd"]

[steps.claude]
model = "claude-opus-5-5"
effort = "medium"
prompt = "/implement-prd {{ prd_path }}"

[[steps]]
name = "checkout"

[steps.cmd]
cmd = "git checkout {{ git.target_branch }}"

[[steps]]
name = "fast_development"
dependencies = ["prd", "implement_prd", "verify_quality"]
```

Step keys (any other key, including the step-level `prompt`, `model` and `effort` of earlier
versions, is rejected):

- `name` (required)
- `dependencies` (opt, default empty) - list of step names that must pass before this step runs.
  Unknown step names and dependency cycles are validation errors for every kind of step.
- `queues` (opt, default empty) - list of execution queue names (see Execution queues), e.g.
  `["tests", "{{ git.worktree }}-code"]`. Each entry is a `minijinja` template. A `queues` value
  that is not an array, an entry that is not a string, an entry that is blank (empty or whitespace
  only), or an entry with invalid template syntax is a validation error naming the step, reported
  together with the other workflow violations. Queues cannot be set from task properties or
  `[properties]`. A grouping step may list queues under the same rules; they are ignored.
- `claude` (opt) - the `[steps.claude]` block.
- `cmd` (opt) - the `[steps.cmd]` block.

A step with both `[steps.claude]` and `[steps.cmd]` is a validation error naming the step, reported
together with the other workflow violations.

`[steps.claude]` keys (any other key is rejected):

- `prompt` (required) - `minijinja` template. A blank prompt or invalid template syntax is a
  validation error naming the step.
- `model` (opt, default `model` in `[properties]`, else `claude-opus-5-5`) - any non-blank string.
  Garage keeps no list of known models, so new models can be used as soon as Claude Code supports
  them. A blank or non-string model is a validation error.
- `effort` (opt, default `effort` in `[properties]`, else `xhigh`) - one of `low`, `medium`, `high`,
  `xhigh`, `max`. An unknown effort is a validation error.

`[steps.cmd]` keys (any other key is rejected):

- `cmd` (required) - command to run, a `minijinja` template. A missing, non-string or blank (empty
  or whitespace only) `cmd`, or a `cmd` with invalid template syntax, is a validation error naming
  the step, reported together with the other workflow violations.

##### Default properties

The optional `[properties]` block holds default properties for all tasks. They have the lowest
priority: task properties and step settings override them. A workflow without `[properties]` has no
defaults.

```toml
[properties]
model = "claude-opus-4-6"
effort = "low"
git_base_branch = "origin/main"
```

- `model` and `effort` are the workflow-wide default model and effort of `claude` steps, used for
  steps that set neither themselves when the task has no override (see Task overrides). They do
  not apply to `cmd` and grouping steps. They are not template variables. The default model is
  passed to Claude Code exactly as written.
- Every other key is a default task property, used when the task properties do not have the key,
  e.g. as a template variable or as `git_worktree`.
- The task's own properties win. Objects are merged recursively: when both the default and the task
  have an object under the same key, the task gets the keys of both, and on a conflict at any level
  the task value wins. When either value is not an object, the task value replaces the default
  entirely. A task without properties, or with properties that are not an object, gets all
  defaults.
- Any TOML value with a JSON equivalent is accepted: strings, integers, floats, booleans, arrays and
  tables (nested tables become nested objects).
- Defaults are applied when a step runs and are never written to the stored task.

`[properties]` is no less strict than task properties. Each of these is a validation error naming
the offending key (e.g. `properties.model`), reported together with the other workflow violations:

- `model` that is not a string or is blank;
- `effort` that is not one of `low`, `medium`, `high`, `xhigh`, `max`;
- a top-level `garage` key (reserved for Garage);
- a top-level key equal to a step name (per-step settings belong in the step itself);
- `git_worktree` that is not a string or is not a valid worktree name;
- a TOML date/time value or a non-finite float (`nan`, `inf`) at any level, which have no JSON
  equivalent.

##### Template for prompts

Use `minijinja` library.

- Each top-level key of the task properties is a template variable, e.g. `{{ git.branch }}`,
  except the reserved `garage` key. Task overrides are not template variables.
- The workflow default properties are template variables like task properties (see Default
  properties): a prompt using `{{ git_base_branch }}` renders for a task that does not set it when
  `[properties]` sets it. The default `model` and `effort` are not template variables.
- The reserved `garage` object is always available and always comes from Garage: `garage.task_id`
  is the ID of the task being run and `garage.project_id` is the ID of its project. A stored
  `garage` property is ignored, and `[properties]` cannot set it.
- A missing variable makes the task `DRAFT`.
- Step `queues` entries and the `cmd` of a `[steps.cmd]` block are rendered with the same variables
  as the step prompt. A missing variable in them makes the task `DRAFT` too.

#### Garage storage

Stores projects and tasks using sqlite database. Provides API for other crates.

Library: `garage-storage`

##### Tables

- projects
    - id: pk, bigint-integer, autoincrement
    - name: text
    - directory: text, not null
    - created_at: datetime-integer
- tasks
    - id: pk, bigint-integer, autoincrement
    - project_id: bigint-integer, references projects.id
    - name: text
    - status: text
    - target_step: text
    - passed_steps: jsonb
    - properties: jsonb
    - created_at: datetime-integer
    - updated_at: datetime-integer
    - next_process_at: datetime-integer, nullable; every write sets it explicitly (the creation
      time for new tasks). Existing databases are migrated automatically: the column is added and
      existing tasks get their `created_at`.

## Tech stack

- Use `clap` library as a command line argument parser.
- Use `sqlite` database and `sqlx` library to access the database.
- Use `minijinja` library for templates.
- Use `tracing` and `tracing-subscriber` for logging.
- Use `rustix` for Unix system calls.
