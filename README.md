# Garage - Agentic workflow

An agentic workflow execution engine that orchestrates multi-step tasks powered by Claude Code and
OpenAI Codex. Define workflows as TOML step chains with dependencies, and Garage runs each step by
launching Claude or Codex in non-interactive mode or a system command — polling for work, resolving
dependencies, and tracking results in SQLite.

## Rationale

In software development, writing code and covering it with tests takes up only part of the entire
feature development lifecycle. The full process also includes: defining the task, designing,
refactoring, working with git, creating pull requests, and so on.

Intuitively, experienced developers have always structured their work as a pipeline. Sometimes it's
even useful to break down research stages into clear, understandable steps.

This task can be solved using agent skills, but it is difficult to achieve a deterministic result
with their help, to preserve the intermediate state, and as they grow, they become extremely
difficult to maintain.

The Garage tool allows you to describe this process in the form of a deterministic workflow.

## Usage

### Server

The `run` subcommand polls the database for active tasks and runs them concurrently.

```
garage run --workflow garage_workflow.toml
```

- `--workflow` — path to the workflow TOML file (default `garage_workflow.toml`)

Press `Esc` twice to gracefully stop. Press `r` or send `SIGUSR1` to reload the workflow file.

### Storage commands

Manages projects and tasks directly. All output is JSON.

```
garage projects add --name "my project" --directory /path/to/repo
garage tasks add --project_id 1 --name "my task" --target_step prd --status ACTIVE
garage tasks get --project_id 1
garage tasks update --id 1 --status FINISHED
garage tasks set-property --id 1 --key specs.proposal_path ./proposals/1.md
```

Each task carries free-form JSON **properties**. `tasks add --properties` and
`tasks update --properties` set the whole object. `tasks set-property` sets one property as a
string and keeps the others. A dot in `--key` addresses nested objects.

### Workflow configuration

Workflows are TOML files defining steps with dependencies and an executor. Each step names its
executor in its own block: `[steps.claude]` runs Claude Code, `[steps.codex]` runs OpenAI Codex,
`[steps.cmd]` runs a system command. A step with none of them is a grouping step that only runs its
dependencies.

```toml
[[steps]]
name = "prd"
output_properties = ["prd_path"]

[steps.claude]
prompt = "/prd {{ proposal_path }}"
effort = "high"
permission_mode = "acceptEdits"

[[steps]]
name = "implement_prd"
dependencies = ["prd"]

[steps.codex]
prompt = "Implement {{ prd_path }} and commit the change."
effort = "medium"
sandbox = "danger-full-access"

[[steps]]
name = "verify_quality"
dependencies = ["implement_prd"]
before = ["checkout"]

[steps.cmd]
cmd = "./scripts/verify.sh"

[[steps]]
name = "checkout"
when = ["target_branch is defined"]

[[steps.output_properties]]
name = "checkout.done"
type = "boolean"

[steps.cmd]
cmd = """
git checkout {{ target_branch }} >&2 &&
echo '{"result": "success", "properties": {"checkout": {"done": true}}}'
"""

[[steps]]
name = "fast_development"
dependencies = ["prd", "implement_prd", "verify_quality"]
```

Each step supports `name`, `dependencies`, `queues`, at most one executor block, hooks,
conditions and output properties:

- `[steps.claude]` — `prompt` (required), `model`, `effort` and `permission_mode` (`auto` by
  default, passed to Claude Code as `--permission-mode`). The prompt is a `minijinja` template with
  task properties as variables. `model` and `effort` accept any non-blank string, passed to the CLI
  as written.
- `[steps.codex]` — `prompt` (required), `model`, `effort` and `sandbox` (`workspace-write` by
  default, passed to Codex as `--sandbox`). Garage runs `codex exec` on your ChatGPT login from
  `codex login`, never on `CODEX_API_KEY`. `workspace-write` keeps `.git` read-only, so a step that
  commits needs `danger-full-access`.
- `[steps.cmd]` — `cmd` (required), a `minijinja` template rendered like a prompt. The command
  runs through `/bin/sh` in the task's working directory (the project directory unless the task
  sets a git worktree) with the server's environment and no stdin, e.g.
  `echo "Hello, \"$ENV_GREETING\"!"`.
- `before`, `after` — steps to run right before and after the step as hooks.
- `when` — `minijinja` conditions over the task properties. If one is false, the step is skipped.
- `output_properties` — properties the step returns: a name, or a table with `name`, `type`
  (`string`, `boolean` or `number`) and `description`. The step ends with an output object
  `{"result": "success" | "failed", "summary": "...", "properties": {...}}`, and Garage saves the
  properties in the task. A `claude` step returns it as structured output, a `codex` step as its
  final message, a `cmd` step prints it on stdout.

#### Default properties

The optional `[properties]` block sets default properties for every task.

```toml
[properties]
claude.model = "claude-opus-5-5"
claude.effort = "high"
codex.effort = "medium"
git_base_branch = "origin/main"
```

- `claude`, `codex` — default `model` and `effort` of the steps of that executor. The flat `model`
  and `effort` keys are rejected.
- Tasks override them with the same keys: `claude` and `codex` for every step, `<step>.claude` and
  `<step>.codex` for one step, e.g.
  `{"codex": {"effort": "low"}, "prd": {"claude": {"model": "claude-fable-5-1"}}}`.

#### Template variables

Each top-level key of the task properties, or of the workflow `[properties]` when the task does not
set it, is available as a template variable, e.g. `{{ target_branch }}`.

Garage provides the reserved `garage` object, always available regardless of the task properties:

| Variable            | Description                      |
|---------------------|----------------------------------|
| `garage.task_id`    | ID of the task being run         |
| `garage.project_id` | ID of the project the task is in |

A `garage` key stored in the task properties is ignored for templates.

```toml
[[steps]]
name = "report"

[steps.claude]
prompt = "Summarize task {{ garage.task_id }} of project {{ garage.project_id }}"
```

#### Git worktree

The `git.target_worktree` task property names the directory of the task's git worktree. Every
`claude`, `codex` and `cmd` step and hook of the task then runs in that directory instead of the
project directory. A step can also return it as an output property.

```
garage tasks set-property --id 1 --key git.target_worktree .claude/worktrees/feat-x
```

#### Execution queues

A step can list `queues` that its step shares with other steps. Each entry is a `minijinja` template
rendered like the prompt. Before a `claude`, `codex` or `cmd` step starts, the task locks every
queue in memory. Grouping steps take no locks.

```toml
[[steps]]
name = "run_tests"
queues = ["tests", "{{ worktree_name }}-code"]

[steps.cmd]
cmd = "cargo test"
```

## Configuration

Set these environment variables:

- `GARAGE_DB_URL` — SQLite database URL (default `sqlite://garage.db`)
- `GARAGE_DB_MAX_CONNECTIONS` — max connections for reading SQLite database
- `GARAGE_RUNNER_INTERVAL` — polling interval in seconds (default `10`)
- `GARAGE_RUNNER_CONCURRENCY` — maximum number of concurrent tasks (default `5`)
- `GARAGE_LOG_DIR` — directory of the per-task log files (no log files when missing or empty)

## Contribution

At the moment, the project is being developed primarily for personal use, and it has a small
strategy and backlog. You can use it as is, contribute your ideas and improvements. But at this
stage, I cannot guarantee either backward compatibility of versions or that I will be able to
quickly provide feedback. Thanks for understanding.
