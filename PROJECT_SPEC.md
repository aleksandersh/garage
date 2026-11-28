# Project specification

Autopilot CLI is an agentic workflow execution engine. It stores tasks in SQLite, reads multi-step
workflow definitions from TOML, resolves step dependencies, and executes each step by launching
Claude Code in non-interactive mode. Shell scripts provide a user-facing workflow on top of the
storage CLI.

## Architecture

The system has three parts:

- **Storage** — SQLite-backed persistence for projects and tasks. Tracks task status, target step,
  passed steps, and metadata. Exposed as a Rust library and a standalone CLI.
- **Workflow engine** — parses TOML workflow configuration into a validated model of steps, their
  prompts, dependencies, and execution parameters (model, effort). Renders step prompts as
  `minijinja` templates with task metadata as variables.
- **Server** — polls storage for active tasks, resolves the next step for each task using the
  workflow, renders and executes step prompts via the executor, and writes results back to storage.
  Runs up to N tasks concurrently, each in its own Claude process.

## Applications and libraries

#### Autopilot server

The program polls the storage for active tasks and runs them concurrently, oldest first.

- Up to `--concurrency` tasks run simultaneously, each in its own Claude process. The single
  polling loop dispatches tasks and waits for a free slot when all slots are taken. A task that is
  already running is skipped.
- For a task it runs the next step towards the task's target step (see Target step and
  dependencies). The step prompt is rendered with the task metadata and executed by Claude in the
  project directory.
- On success the step is added to the task's passed steps. When the target step passes, the task
  becomes `FINISHED`. On failure the task becomes `DRAFT`.
- If running a step crashes, the task becomes `DRAFT` and is not run again until the server
  restarts.
- SIGINT or SIGTERM stop all running Claude processes. The tasks stay `ACTIVE`.
- Pressing `Esc` twice starts no new steps and stops the server after all running steps finish and
  their results are saved.
- `SIGUSR1` or pressing `r` reloads the workflow file specified by `--workflow`. The file is read
  and validated immediately, even while a step is running. On success the in-memory workflow is
  replaced and the server logs `workflow '<path>' loaded`. On failure the errors are logged and the
  current workflow is kept. A running step finishes with the workflow it started with; the new
  workflow applies only to subsequent task picks. When the server is idle, a successful reload makes
  it check for tasks right away instead of waiting the remaining poll interval; a failed reload does
  not. `SIGHUP` is not used because closing the terminal sends it to both the server and the running
  Claude. The `r` key follows the same detection as `Esc`: a standalone byte is a press, but the
  same byte inside an escape sequence (e.g. `Alt+r`) is not.

Binary: `aps`

##### Target step and dependencies

- `target_step` is the step the task has to reach. `passed_steps` lists the steps the task has
  completed.
- Before the target step, its dependencies run depth first in their declared order, each once.
  E.g. `write_code` with dependencies `["write_prd", "setup_environment"]`, where `write_prd`
  depends on `["create_worktree", "checkout_branch"]`, runs `create_worktree`, `checkout_branch`,
  `write_prd`, `setup_environment` and then `write_code`.
- Passed dependencies are skipped. The target step always runs.

##### Task overrides

The task metadata can override the model and effort of the workflow steps:

- `model` and `effort` top-level keys apply to every step of the task.
- `model` and `effort` under a step name apply only to that step, e.g.
  `{"prd": {"model": "claude-fable-5-1"}}`. They take priority over the top-level keys.
- An unknown model or effort makes the task `DRAFT`.

##### Git worktree

The `git_worktree` top-level key of the task metadata names a git worktree for Claude to create and
work in (`claude -w <git_worktree>`). An invalid name makes the task `DRAFT`.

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

For each step the server renders the step's prompt template via `minijinja` with the task metadata
as template variables (see Template for prompts) and passes the result to the executor. The executor
runs Claude Code in non-interactive mode with `auto` permission mode in the project directory,
using the step's model and effort (or the task overrides if present).

##### CLI

- `aps --interval ? --workflow ? --concurrency ?`
    - `interval` - (opt default `10`) interval of polling tasks in seconds
    - `workflow` - (opt default `autopilot_workflow.toml`)
    - `concurrency` - (opt default `5`) maximum number of tasks to run simultaneously

##### Environment variables

- `AUTOPILOT_DB_URL` - sqlite db url.
- `AUTOPILOT_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.

#### Autopilot executor

Executes prompt using Claude code non-interactive mode in `auto` permission mode.

Binary: `autopilot-executor`\
Library: `autopilot-executor`

- `autopilot-executor --dir ? --model ? --effort ? --worktree ? --prompt ?`
    - `dir` - (opt, default current directory)
    - `model` - (opt, default `claude-opus-4-6`)
    - `effort` - (opt, default `xhigh`)
    - `worktree` - (opt) git worktree for Claude to create and work in
    - `prompt` - (required) prompt to execute

#### Autopilot workflow

Receives workflow TOML configuration and returns parsed and valid model.

Binary: `autopilot-workflow`\
Library: `autopilot-workflow`

Input: TOML config of the workflow\
Output: Workflow model

Step properties:

- `name` (required)
- `prompt` (required)
- `model` (opt, default `claude-opus-4-6`)
- `effort` (opt, default `xhigh`)
- `dependencies` (opt, default empty) - list of step names that must pass before this step runs.

##### Template for prompts

Use `minijinja` library.

- Each top-level key of the task metadata is a template variable, e.g. `{{ git.branch }}`. Task
  overrides are not template variables.
- `autopilot_task_id` and `autopilot_project_id` are always available.
- A missing variable makes the task `DRAFT`.

#### Autopilot storage

Stores projects and tasks using sqlite database. Provides API for other crates and standalone binary
to access the database directly.

Binary: `autopilot-storage` (crate: `autopilot-storage-cli`)\
Library: `autopilot-storage`

##### CLI

Commands: add project, add task, update task, get all tasks.
Output of all the commands should be always in JSON format.

- `autopilot-storage projects get --id ?`
    - `id` - (opt) get a single project by its ID
- `autopilot-storage projects add --name ? --directory`
    - `name` - (opt) name of the project
    - `directory` - (opt) directory of the project
- `autopilot-storage tasks get --project_id ? --id ?`
    - `project_id` - (opt) filter tasks by project_id
    - `id` - (opt) get a single task by its ID
- `autopilot-storage tasks add --project_id ? --name ? --target_step ? --metadata {}`
    - `project_id` - (required) id of the project
    - `name` - (opt) name of the task
    - `target_step` - (opt) target step of the task
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `metadata` - (opt) task metadata
- `autopilot-storage tasks update --id ? --project_id ? --name ? --target_step ? --passed_steps [] --metadata {}`
    - `id` - (required) update task by its ID
    - `project_id` - (opt) update task project if present
    - `name` - (opt) update task name if present
    - `target_step` - (opt) update task target step if present
    - `passed_steps` - (opt) replace task passed steps with a JSON array of step names if present
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `metadata` - (opt) update task metadata if present
- `autopilot-storage tasks add-property --id ? --key ? ?` - updates task metadata
    - `id` - (required) update task by its ID
    - `key` - (required) key of the property
    - last positional argument - (required) value of the property

##### Tables

- projects
    - id: pk, bigint-integer, autoincrement
    - name: text
    - directory: text
    - created_at: datetime-integer
- tasks
    - id: pk, bigint-integer, autoincrement
    - project_id: bigint-integer, references projects.id
    - name: text
    - status: text
    - target_step: text
    - passed_steps: jsonb
    - metadata: jsonb
    - created_at: datetime-integer
    - updated_at: datetime-integer

##### Environment variables

- `AUTOPILOT_DB_URL` - sqlite db url.
- `AUTOPILOT_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.

## Workflow scripts

Shell scripts in `.scripts/` provide a user-facing workflow on top of the storage CLI. The default
workflow TOML defines the step chain: `prd` → `implement_prd` → `verify_quality` →
`fast_development` → `git:commit_changes`.

- `add_prd_task.sh <proposal_path>` — creates an `ACTIVE` task targeting the `prd` step with the
  proposal's absolute path in the `proposal_path` metadata key.
- `execute_prd.sh <task_id>` — continues a finished PRD task to implementation. Validates that the
  task exists, has status `FINISHED` and target step `prd`. Updates it to status `ACTIVE` with
  target step `fast_development`. Exits non-zero with a descriptive error if validation fails.
- `add_fast_development_task.sh <prd_path>` — creates a new `ACTIVE` task targeting
  `fast_development` with the `prd` step already passed.
- `move_to_fast_development.sh <prd_path>` — finds the latest task matching the given PRD path,
  validates it is `FINISHED` on `prd`, and updates it to `ACTIVE` with target step
  `fast_development`.
- `git_commit_changes.sh <task_id>` — continues a finished fast-development task to commit. Validates
  that the task exists, has status `FINISHED` and target step `fast_development`. Updates it to
  status `ACTIVE` with target step `git:commit_changes`. Exits non-zero with a descriptive error if
  validation fails.

## Tech stack

- Use `clap` library as a command line argument parser.
- Use `sqlite` database and `sqlx` library to access the database.
- Use `minijinja` library for templates.
- Use `tracing` and `tracing-subscriber` for logging.
- Use `rustix` for Unix system calls.
