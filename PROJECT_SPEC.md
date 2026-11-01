# Project specification

This project is a very small task-tracker based on the SQLite database.

## Project structure

- autopilot-cli/
    - target/
    - autopilot-common/
        - src/
            - task.rs
            - project.rs
            - storage-config.rs
    - autopilot-storage-cli/
        - src/main.rs
    - autopilot-storage/
        - src/storage.rs
    - autopilot-executor/
        - src/main.rs
        - src/executor.rs
    - autopilot-server/
        - src/main.rs
        - src/server.rs

## Applications and libraries

#### Autopilot server

The program periodically (every 10 seconds) reads active tasks (status `Active`) from the storage
and executes them.

- It runs one task at a time: the oldest active task whose target step names a step of the
  workflow. Active tasks with an empty or unknown target step are skipped.
- It runs the first dependency of the target step that the task hasn't passed yet, or the target
  step itself when every dependency is passed (see Target step and dependencies).
- It renders the step prompt with the task metadata and runs it in the project directory (or the
  server's working directory) with the step's model and effort, unless the task overrides them.
- On success the step is added to the task's passed steps. A passed dependency keeps the task
  `ACTIVE` on the same target step. A passed target step moves the task to the target step's
  `on_complete` step, or makes it `FINISHED` on the last step. On failure it becomes `DRAFT` on the
  same target step and keeps its passed steps.
- After a run it looks for the next task right away. It waits `interval` only when there is
  nothing to run.
- SIGINT or SIGTERM stop the server. A running Claude gets the same signal and the server waits for
  it before exiting.
- `Esc` prints `Press Esc twice to exit`. A second `Esc` within 1.5 seconds stops the server: at
  once when no task is running, otherwise it prints `Waiting for the active task completion and
  exit`, lets the running step finish without starting new tasks and then exits. Escape sequences
  such as arrow keys are not `Esc` presses.
- Keys are read from stdin when it is a pipe or a terminal with the server in the foreground. The
  terminal is switched to non-canonical mode without echo and restored on exit.

Binary: `aps`

##### Target step and dependencies

- The task's `target_step` is the step the task has to reach. Its `passed_steps` lists the steps
  the task has completed, in completion order. New tasks start with empty passed steps.
- The dependencies of the target step are walked depth first in their declared order: the
  dependencies of a dependency come before it. A step reachable by several paths is listed once.
  E.g. `write_code` with dependencies `["write_prd", "setup_environment"]`, where `write_prd` has
  dependencies `["create_worktree", "checkout_branch"]`, runs `create_worktree`,
  `checkout_branch`, `write_prd`, `setup_environment` and then `write_code`.
- Dependencies in `passed_steps` are skipped. The target step always runs once its dependencies
  are passed, even if it's in `passed_steps` already.
- A step is added to `passed_steps` only once.

##### Task overrides

The task metadata can override the model and effort of the workflow steps:

- `model` and `effort` top-level keys apply to every step of the task.
- `model` and `effort` keys of the object under a step name apply only to that step, e.g.
  `{"prd": {"model": "claude-fable-5-1"}}`. The step name matches exactly.
- A step override takes priority over a task override, which takes priority over the workflow step.
- Every override in the metadata must be a known model or effort string, also overrides of other
  steps. Otherwise the task becomes `DRAFT` on the same step without running Claude.

##### Git worktree

The `git_worktree` top-level key of the task metadata names a git worktree for Claude to create and
work in:

- A valid worktree name runs Claude with `-w <git_worktree>` for every step of the task. Claude
  still starts in the project directory (or the server's working directory).
- An absent or `null` key runs Claude without `-w`.
- Any other value (a string that isn't a valid worktree name, a number, an object, ...) makes the
  task `DRAFT` on the same target step without running Claude.

A valid worktree name follows the rules of Claude Code and of git branch names (Claude names the
branch `worktree-<name>`):

- It is a string of 1 to 64 characters that doesn't start with `-`.
- It consists of `/`-separated segments. Each segment is non-empty and contains only letters,
  digits, dots, underscores and dashes.
- No segment is `.`, `..` or `.git` (case-insensitive, trailing dots ignored).
- It doesn't contain `..` and doesn't end with `.` or `.lock`.

##### CLI

- `aps --interval ? --workflow ?`
    - `interval` - (opt default `10`) interval of polling tasks in seconds
    - `workflow` - (opt default `autopilot_workflow.toml`)

##### Environment variables

- `AUTOPILOT_DB_URL` - sqlite db url.
- `AUTOPILOT_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.

#### Autopilot executor

Executes prompt using Claude code non-interactive mode. Claude always runs in `auto` permission mode
(`--permission-mode auto`): nobody can approve permission prompts in non-interactive mode, so in the
default mode Claude is denied tools like file writes.

Binary: `autopilot-executor`\
Library: `autopilot-executor`

- `autopilot-executor --dir ? --model ? --effort ? --worktree ? --prompt ?`
    - `dir` - (opt, default current directory)
    - `model` - (opt, default `claude-opus-4-6`)
    - `effort` - (opt, default `xhigh`)
    - `worktree` - (opt) git worktree for Claude to create and work in, passed to Claude as `-w`.
      Must be a valid worktree name (see Git worktree).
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
- `on_complete` (opt)
- `dependencies` (opt, default empty) - list of step names that must pass before this step runs.
  Every name must be a step of the workflow.

##### Template for prompts

Use `minijinja` library.

The server renders the prompt of the task's current step before running it:

- Each top-level key of the task metadata is a template variable with its JSON value. Nested values
  are reachable with template syntax, e.g. `{{ git.branch }}`.
- Task overrides are not template variables: neither the top-level `model` and `effort` keys nor
  the `model` and `effort` keys of the object under a step name.
- `git_worktree` stays a template variable, e.g. `{{ git_worktree }}`.
- Metadata that is missing, `null` or not a JSON object gives the template no metadata variables.
- `autopilot_task_id` and `autopilot_project_id` are template variables with the task's `id` and
  `project_id`, e.g. `{{ autopilot_task_id }}`. They are always set, whatever the metadata is, and
  take priority over metadata keys of the same name.
- Rendering is strict: a variable or attribute the metadata doesn't have fails the render, and the
  task becomes `DRAFT` on the same step without running Claude.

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

## Tech stack

- Use `clap` library as a command line argument parser.
- Use `sqlite` database and `sqlx` library to access the database.
- Use `minijinja` library for templates.
