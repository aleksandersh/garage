# Autopilot CLI

An agentic workflow execution engine that orchestrates multi-step tasks powered by Claude Code.
Define workflows as TOML step chains with dependencies, and Autopilot runs each step by launching
Claude in non-interactive mode — polling for work, resolving dependencies, and tracking results in
SQLite.

## Usage

### Server (`aps`)

The server polls the database for active tasks and runs them concurrently.

```
aps --workflow autopilot_workflow.toml
```

- `--workflow` — path to the workflow TOML file (default `autopilot_workflow.toml`)

Press `Esc` twice to gracefully stop. Press `r` or send `SIGUSR1` to reload the workflow file.

### Storage CLI (`autopilot-storage`)

Manages projects and tasks directly. All output is JSON.

```
autopilot-storage projects add --name "my project" --directory /path/to/repo
autopilot-storage tasks add --project_id 1 --name "my task" --target_step prd --status ACTIVE
autopilot-storage tasks get --project_id 1
autopilot-storage tasks update --id 1 --status FINISHED
```

### Workflow configuration

Workflows are TOML files defining steps with prompts, dependencies, and execution parameters.
Step prompts are `minijinja` templates with task metadata as variables.

```toml
[[steps]]
name = "prd"
prompt = "/prd {{ proposal_path }}"
effort = "high"

[[steps]]
name = "implement_prd"
prompt = "/implement-prd {{ prd_path }}"
dependencies = ["prd"]
```

Each step supports `name`, `prompt`, `model`, `effort`, and `dependencies`.

#### Template variables

Each top-level key of the task metadata is available as a template variable, e.g.
`{{ git.branch }}`. A missing variable makes the task `DRAFT`.

These predefined variables are always available, regardless of the task metadata:

| Variable               | Description                      |
|------------------------|----------------------------------|
| `autopilot_task_id`    | ID of the task being run         |
| `autopilot_project_id` | ID of the project the task is in |

They take precedence over metadata keys with the same name.

```toml
[[steps]]
name = "report"
prompt = "Summarize task {{ autopilot_task_id }} of project {{ autopilot_project_id }}"
```

## Configuration

Set these environment variables:

- `AUTOPILOT_DB_URL` — SQLite database URL
