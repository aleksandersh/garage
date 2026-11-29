# Project specification

Garage CLI is an agentic workflow execution engine. It stores tasks in SQLite, reads multi-step
workflow definitions from TOML, resolves step dependencies, and executes each step by launching
Claude Code in non-interactive mode.

## Architecture

The system has four parts:

- **Storage** — SQLite-backed persistence for projects and tasks. Tracks task status, target step,
  passed steps, and properties. Exposed as a Rust library.
- **Workflow engine** — parses TOML workflow configuration into a validated model of steps, their
  prompts, dependencies, execution parameters (model, effort), and default task properties. Renders
  step prompts as `minijinja` templates with task properties as variables.
- **Runner** — polls storage for active tasks, resolves the next step for each task using the
  workflow, renders and executes step prompts via the executor, and writes results back to storage.
  Runs up to N tasks concurrently, each in its own Claude process. Receives storage configuration
  and stop/reload events as explicit parameters from the CLI.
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

The runner polls the storage for active tasks and runs them concurrently, oldest first. It
receives a `StorageConfig` and an `EventSource` from the CLI — it does not read environment
variables, handle signals, or interact with the terminal.

- Up to N tasks run simultaneously (concurrency is set by the CLI), each in its own Claude process.
  The single polling loop dispatches tasks and waits for a free slot when all slots are taken. A
  task
  that is already running is skipped.
- For a task it runs the next step towards the task's target step (see Target step and
  dependencies). The step prompt is rendered with the task properties and executed by Claude in the
  project directory.
- After a step finishes, the runner saves the result in a single transaction: it reads the current
  task, checks whether it is still `ACTIVE`, decides the new state from the fresh data, and writes
  only status and passed steps. Target step, properties, name, and project are never written by the
  runner, so changes made to them during a step are preserved.
- On success the step is added to the task's current passed steps. When the finished step equals the
  task's current target step, the task becomes `FINISHED`; otherwise it stays `ACTIVE`. On failure
  the task becomes `DRAFT`. On interruption the task is left unchanged.
- If the task is no longer `ACTIVE` when the result is saved, the result is discarded and the task
  is left as it is.
- If running a step crashes, the runner reads the fresh task and sets it to `DRAFT` only if it is
  still `ACTIVE`, using the same transactional approach. The task is not run again until the server
  restarts.
- Stop and reload events arrive through the injected `EventSource` trait. The CLI implements this
  trait by combining Unix signal listeners (SIGINT, SIGTERM for cancel; SIGUSR1 for reload) with
  keyboard input (double-Esc for graceful stop; standalone `r` for reload).
- Cancel events stop all running Claude processes. The tasks stay `ACTIVE`.
- Graceful stop starts no new steps and stops the server after all running steps finish and
  their results are saved.
- Reload reads and validates the workflow file specified by `--workflow`. On success the in-memory
  workflow is replaced and the server logs `workflow '<path>' loaded`. On failure the errors are
  logged and the current workflow is kept. A running step finishes with the workflow it started
  with;
  the new workflow, including its default properties, applies only to subsequent task picks, also
  for further steps of already active tasks. When the server is idle, a successful
  reload makes it check for tasks right away instead of waiting the remaining poll interval; a
  failed
  reload does not.

Library: `garage-runner`

##### Target step and dependencies

- `target_step` is the step the task has to reach. `passed_steps` lists the steps the task has
  completed.
- Before the target step, its dependencies run depth first in their declared order, each once.
  E.g. `write_code` with dependencies `["write_prd", "setup_environment"]`, where `write_prd`
  depends on `["create_worktree", "checkout_branch"]`, runs `create_worktree`, `checkout_branch`,
  `write_prd`, `setup_environment` and then `write_code`.
- Passed dependencies are skipped. The target step always runs.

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

The task properties can override the model and effort of the workflow steps:

- `model` and `effort` top-level keys apply to every step of the task.
- `model` and `effort` under a step name apply only to that step, e.g.
  `{"prd": {"model": "claude-fable-5-1"}}`. They take priority over the top-level keys.
- The model of a step is resolved with this priority, highest first: task property `<step>.model`,
  task property `model`, the step's `model` in the workflow, `model` in the workflow
  `[properties]`, the built-in default `claude-opus-5-5`. The effort is resolved the same way, with
  the built-in default `xhigh`. Model and effort are resolved independently.
- A `model` override is any non-blank string, including models Garage does not know (e.g.
  `claude-opus-6-0`, `opus`). A blank or non-string `model` makes the task `DRAFT` with an error
  naming the override key (`model` or `<step>.model`).
- An unknown effort makes the task `DRAFT`.

##### Git worktree

The `git_worktree` top-level key of the task properties names a git worktree for Claude to create
and work in (`claude -w <git_worktree>`). An invalid name makes the task `DRAFT`.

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
- Target step passed: `<task>: finished, now FINISHED: target step '<target>' passed`.
- Step failed: `<task>: finished, now DRAFT: step '<step>' failed`.
- Step crashed: `<task>: finished, now DRAFT: step '<step>' crashed`.
- Status changed during the run: `<task>: finished, now <STATUS>: status changed during step
  '<step>'`.
- Server stopped during the step: `<task>: stopped, still ACTIVE: step '<step>' interrupted`.

A task run starts when the server begins the first step of a task and ends when the target step
passes, a step fails or crashes, the task status changes during a step, or the server stops during
a step. A dependency that passes does not end the run; the next step continues the same run without
a new task start line. After a restart, the first step of an active task begins a new run. A
discarded result or a result that cannot be saved does not end the run.

##### Prompt execution

For each step the server renders the step's prompt template via `minijinja` with the task properties
merged with the workflow default properties as template variables (see Template for prompts) and
passes the result to the executor. The executor runs Claude Code in non-interactive mode with `auto`
permission mode in the project directory, using the model and effort resolved for the step (see
Task overrides). The model is passed to Claude
Code exactly as written (no case change, trimming, or aliasing); Claude Code, not Garage, decides
whether it exists. A step whose model Claude Code rejects fails like any other failed step.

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
default properties.

##### Environment variables

All environment variables are read by `garage-cli` and passed to libraries as configuration structs.

- `GARAGE_DB_URL` - (default `sqlite://garage.db`) sqlite db url.
- `GARAGE_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.
- `GARAGE_RUNNER_INTERVAL` - (default `10`) interval of polling tasks in seconds.
- `GARAGE_RUNNER_CONCURRENCY` - (default `5`) maximum number of tasks to run simultaneously.

#### Garage executor

Executes prompt using Claude code non-interactive mode in `auto` permission mode.

Library: `garage-executor`

#### Garage workflow

Receives workflow TOML configuration and returns parsed and valid model.

Library: `garage-workflow`

Input: TOML config of the workflow\
Output: Workflow model

The workflow file has `[[steps]]` and an optional `[properties]` block.

Step properties:

- `name` (required)
- `prompt` (required)
- `model` (opt, default `model` in `[properties]`, else `claude-opus-5-5`) - any non-blank string.
  Garage keeps no list of known models, so new models can be used as soon as Claude Code supports
  them. A blank or non-string model is a validation error.
- `effort` (opt, default `effort` in `[properties]`, else `xhigh`) - one of `low`, `medium`, `high`,
  `xhigh`, `max`. An unknown effort is a validation error.
- `dependencies` (opt, default empty) - list of step names that must pass before this step runs.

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

- `model` and `effort` are the workflow-wide default model and effort, used for steps that set
  neither themselves when the task has no override (see Task overrides). They are not template
  variables. The default model is passed to Claude Code exactly as written.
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
the
offending key (e.g. `properties.model`), reported together with the other workflow violations:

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

## Tech stack

- Use `clap` library as a command line argument parser.
- Use `sqlite` database and `sqlx` library to access the database.
- Use `minijinja` library for templates.
- Use `tracing` and `tracing-subscriber` for logging.
- Use `rustix` for Unix system calls.
