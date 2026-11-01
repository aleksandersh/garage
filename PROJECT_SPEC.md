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

Binary: `aps`

##### CLI

- `aps --interval ? --workflow ?`
    - `interval` - (opt default `10`) interval of polling tasks in seconds
    - `workflow` - (opt default `autopilot_workflow.toml`)

##### Environment variables

- `AUTOPILOT_DB_URL` - sqlite db url.
- `AUTOPILOT_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.

#### Autopilot executor

Executes prompt using Claude code non-interactive mode.

Binary: `autopilot-executor`\
Library: `autopilot-executor`

- `autopilot-executor --dir ? --model ? --effort ? --prompt ?`
    - `dir` - (opt, default current directory)
    - `model` - (opt, default `claude-opus-4-6`)
    - `effort` - (opt, default `xhigh`)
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

##### Template for prompts

Use `minijinja` library.

TBD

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
- `autopilot-storage tasks add --project_id ? --name ? --step ? --metadata {}`
    - `project_id` - (required) id of the project
    - `name` - (opt) name of the task
    - `step` - (opt) current step of the task
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `metadata` - (opt) task metadata
- `autopilot-storage tasks update --id ? --project_id ? --name ? --step ? --metadata {}`
    - `id` - (required) update task by its ID
    - `project_id` - (opt) update task project if present
    - `name` - (opt) update task name if present
    - `step` - (opt) update task step if present
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `metadata` - (opt) update task metadata if present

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
    - step: text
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
