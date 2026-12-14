# Project specification

Garage CLI is an agentic workflow execution engine. It stores tasks in SQLite, reads multi-step
workflow definitions from TOML, resolves step dependencies, and executes each step with its
executor: Claude Code in non-interactive mode, OpenAI Codex in non-interactive mode on the ChatGPT
subscription login, or a system command. A step without an executor only groups its dependencies. A
step can run other steps right before and after it as hooks, and run only on a condition. A step can
declare the properties it returns: it ends with an output object holding its result, a summary and
those properties, which Garage saves in the task. A task can name the directory of its git worktree,
and every step of the task then runs in that directory. The server prints what each step says and
how it ends, and can keep every event of a task in its own log files.

## Architecture

The system has four parts:

- **Storage** — SQLite-backed persistence for projects and tasks. Tracks task status, target step,
  passed steps, and properties. Validates the `git`, `claude` and `codex` properties and stores
  `git.target_worktree` resolved against the task's project directory. Exposed as a Rust library.
- **Workflow engine** — parses TOML workflow configuration into a validated model of steps, their
  executors (`claude` with its prompt, model, effort and permission mode, `codex` with its prompt,
  model, effort and sandbox, or `cmd` with its command), dependencies, hooks (`before`, `after`),
  conditions (`when`), queues, output properties, and default task properties. Renders step prompts
  and commands as `minijinja` templates and evaluates conditions as `minijinja` expressions with
  task properties as variables.
- **Runner** — polls storage for active tasks that are ready to run, resolves the next step for each
  task using the workflow, runs its hooks, checks its conditions, renders and executes step prompts
  and commands via the executor in the task's working directory, logs Claude's and Codex's progress
  as it arrives, reads and validates step output objects, and writes results and returned
  properties back to storage. Runs up to N tasks concurrently, each in its own Claude, Codex or
  command process. Holds in-memory locks on the execution queues of running steps and postpones
  tasks that cannot start yet. Receives storage configuration and stop/reload events as explicit
  parameters from the CLI. Provides the logging layers that print the server output and write
  every event of a task to the task's log files.
- **CLI** — single `garage` binary that exposes the runner as the `run` subcommand and storage
  operations as `projects` and `tasks` subcommands. Reads all environment variables and owns
  keyboard/terminal handling (raw mode, stdin reading, double-Esc and standalone `r` detection),
  passing configuration structs and an event source to libraries.

## Applications and libraries

#### Garage CLI

The single `garage` binary exposes the runner as the `run` subcommand and storage operations as
`projects` and `tasks` subcommands. It reads all environment variables (`GARAGE_DB_URL`,
`GARAGE_DB_MAX_CONNECTIONS`, `GARAGE_RUNNER_INTERVAL`, `GARAGE_RUNNER_CONCURRENCY`,
`GARAGE_LOG_DIR`), constructs configuration structs, and passes them to libraries. For `garage run`
it installs the logging layers of the runner (see Logging): the terminal layer and, when
`GARAGE_LOG_DIR` is set and not empty, the task log layer built from a `LogConfig` holding that
directory. It owns keyboard/terminal handling: switching
to raw mode via `rustix::termios`, reading stdin on a dedicated thread, detecting double-Esc
(standalone Esc bytes not part of escape sequences, pressed twice within a window) and standalone
`r` presses. `SIGHUP` is not used because closing the terminal sends it to both the server and the
running Claude. The `r` key follows the same detection as `Esc`: a standalone byte is a press, but
the same byte inside an escape sequence (e.g. `Alt+r`) is not. It combines keyboard events with
Unix signal listeners into an `EventSource` implementation that it passes to the runner.

Binary: `garage` (crate: `garage-cli`)

#### Garage runner

The runner polls the storage for active tasks that are ready to run and runs them concurrently,
oldest first. It receives a `StorageConfig`, a `LogConfig` and an `EventSource` from the CLI — it
does not read environment variables, handle signals, or interact with the terminal.

- The runner picks only `ACTIVE` tasks whose `next_process_at` is not later than the current time
  (see Processing delay).
- Up to N tasks run simultaneously (concurrency is set by the CLI), each in its own Claude, Codex or
  command process. A `codex` or `cmd` step takes a slot like a `claude` step. A step run, its hooks
  included, takes one slot; its hooks run one after another. The single polling loop dispatches
  tasks and waits for a free slot when all slots are taken. A task that is already running is
  skipped. A task postponed before anything of its step run started does not take a slot; the slot
  stays free for other ready tasks.
- For a task it runs the next step towards the task's target step (see Target step and dependencies)
  as a step run: the step's `before` hooks, its `when` conditions, the step itself and its `after`
  hooks (see Step hooks and conditions). Before the step starts, the task passes the start checks
  (see Start checks). The step runs with its executor (see Step execution): a `claude` step renders
  its prompt with the task properties and runs Claude in the task's working directory; a `codex`
  step renders its prompt and runs Codex in the task's working directory; a `cmd` step renders its
  command and runs it in the task's working directory; a grouping step runs nothing and passes at
  once. The working directory is the project directory, or the directory in `git.target_worktree`
  when the task sets it (see Target worktree).
- After a step run finishes, the runner saves the result in a single transaction: it reads the
  current task, checks whether it is still `ACTIVE`, decides the new state from the fresh data, and
  writes only status and passed steps. Target step, name, and project are never written by the
  runner, and properties only by merging the properties a step or hook returns into the fresh task
  properties (see Step output), so changes made to them during a step are preserved.
- On success the step is added to the task's current passed steps. When the finished step equals the
  task's current target step, the task becomes `FINISHED`; otherwise it stays `ACTIVE`. On failure
  of a `claude`, `codex` or `cmd` step process, a failed Codex turn, a `failed` result, an output
  that does not match the declaration, returned properties that cannot be saved, a failed target
  directory check, or a flat `model` or `effort` task property stored before the executor settings
  (see Task overrides), the task becomes `CANCELLED` (see Step execution, Step output and Start
  checks). Any other failed start check or condition of the step makes the task `DRAFT` for every
  kind of step. Every failure of a hook makes the task `CANCELLED` (see Hook outcomes). On
  interruption the task is left unchanged.
- If the task is no longer `ACTIVE` when the result is saved, the result is discarded and the task
  is left as it is.
- If running a step crashes, the runner reads the fresh task and sets it to `DRAFT` only if it is
  still `ACTIVE`, using the same transactional approach; if a hook crashes, it sets the task to
  `CANCELLED` the same way. The task is not run again until the server restarts.
- Stop and reload events arrive through the injected `EventSource` trait. The CLI implements this
  trait by combining Unix signal listeners (SIGINT, SIGTERM for cancel; SIGUSR1 for reload) with
  keyboard input (double-Esc for graceful stop; standalone `r` for reload).
- Cancel events stop all running Claude, Codex and command processes by sending them the received
  signal (`SIGINT` or `SIGTERM`). For a `cmd` step the signal reaches only the shell started by
  Garage, not the processes the command starts. Codex exits with code 1 instead of dying from the
  signal; the step is still interrupted, not failed. The tasks stay `ACTIVE`. The queue locks of the
  interrupted steps are released when the steps end.
- Graceful stop starts no new steps, so it takes no new queue locks, and stops the server after all
  running steps finish and their results, returned properties included, are saved. A step run
  stopped during a `before` hook lets the hook finish and does not start the step or the remaining
  hooks; a step run stopped during the step or an `after` hook finishes the step and its `after`
  hooks and saves the result.
- Reload reads and validates the workflow file specified by `--workflow`. On success the in-memory
  workflow is replaced and the server logs `workflow '<path>' loaded`. On failure the errors are
  logged and the current workflow is kept. A running step run, its hooks included, finishes with the
  workflow it started with; the new workflow, including its default properties, step queues,
  executors, permission modes, sandboxes, hooks and conditions, applies only to subsequent task
  picks, also for further steps of already active tasks. A running step keeps its executor settings
  (model, effort, permission mode, sandbox) and the queue locks it took. When the server is idle, a
  successful reload makes it check for tasks right away instead of waiting the remaining poll
  interval; a failed reload does not.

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
- A passed dependency is skipped entirely: its hooks and conditions do not run. A dependency that
  has not passed and the target step run with their hooks and conditions (see Step hooks and
  conditions). The step's dependencies run before its `before` hooks, as separate steps with their
  own hooks; its conditions affect only the step itself, not its dependencies.

##### Step hooks and conditions

A step can run other steps right before it (`before`), right after it (`after`), and run only on a
condition (`when`) (see Garage workflow). Hooks are ordinary workflow steps referenced by name.

When the runner reaches a step, it runs the step run:

1. Each `before` hook in declared order.
2. The `when` expressions in declared order (see Conditions).
3. The step itself, with its start checks, if all `when` expressions are true.
4. Each `after` hook in declared order, only if the step ran and succeeded.
5. The result is saved.

- A hook runs as the step it names: with that step's executor (`claude`, `codex`, `cmd` or
  grouping), start checks, queues, model and effort resolution (including `<hook>.claude` and
  `<hook>.codex` overrides), permission mode, sandbox, working directory (see Target worktree), and
  output printing. Only its failure outcome differs (see Hook outcomes).
- A hook's own `before`, `when` and `after` apply when it runs as a hook. A hook whose `when` is
  false is skipped and counts as succeeded; its own `after` hooks do not run. A hook's own
  `dependencies` are not run and not checked when it runs as a hook.
- Hooks run every time the step runs: on each pick, after a postponement, after an interruption,
  after a server restart, and after the task is made `ACTIVE` again. A hook is never added to the
  passed steps. A step listed more than once in `before` or `after` runs for each entry. Any step
  may be a hook and also a dependency or target step elsewhere; as a dependency or target step it is
  added to the passed steps as usual.
- Each hook and the step render their templates with the task properties as stored when they
  start, so a value returned by an earlier hook (see Step output) or set by it with
  `garage tasks set-property` is visible to later hooks, `when`, and the step's prompt, command and
  queue names. The same holds for `git.target_worktree`: a hook that returns or sets it moves every
  later hook and the step of the same step run into that directory.
- After each hook process and after the step process, the runner reads the fresh task. If it is no
  longer `ACTIVE`, the step run stops and the task is left as it is.
- A step run that does not complete (postponed, interrupted, stopped because the task changed, or
  ended by a failure after which the task is made `ACTIVE` again) runs again in full on the next
  pick: the `before` hooks, `when`, the step and the `after` hooks all run again, even if the step
  itself had already succeeded.
- Processes started by Garage inherit the server's environment unchanged: Garage does not set
  `GARAGE_DB_URL` for them and does not put the `garage` binary on their `PATH`. For a hook calling
  `garage tasks set-property` to update the task being run, `garage` must be on `PATH` and
  `GARAGE_DB_URL` must reach the server's database from the project directory, e.g.
  `sqlite:///abs/path/garage.db`. With the default relative `sqlite://garage.db`, a hook running in
  the project directory opens a different database.

**Conditions.** Each `when` expression is a `minijinja` expression evaluated with the same
variables as the step prompt (see Template for prompts): the fresh task properties, read after the
`before` hooks, merged with the workflow default properties, plus the `garage` object.

- The `is defined` test (`spec_file is defined`) checks for a variable without failing. Any other
  use of a missing variable is a condition error.
- An expression must evaluate to a boolean (`true` or `false`). Any other value, including the
  strings `"true"`/`"false"`, numbers and `none`, is a condition error naming the step and the
  expression. `garage tasks set-property` stores strings, so conditions compare with strings, e.g.
  `spec.exists == 'true'`. A `boolean` output property is stored as a JSON boolean, so a condition
  uses it directly, e.g. `review.has_issues`.
- Expressions are evaluated in declared order and stop at the first that is false or fails. If all
  are true (or `when` is empty), the step runs.
- A condition error makes the task `DRAFT` for the step itself and `CANCELLED` for a hook.
- If one is false, the step is skipped: it renders nothing, does not check the project directory or
  the target directory, takes no queue locks, starts no process, and its `after` hooks do not run. It is added to the
  passed steps; the task becomes `FINISHED` if it is the target step, otherwise it stays `ACTIVE`
  and the next step continues the same task run. A hook skipped this way is not added to the passed
  steps and counts as succeeded.

**Hook outcomes.**

- Success: the next hook, `when`, or the step runs.
- Failure: every failure of a hook makes the task `CANCELLED`, whatever its executor: its process
  fails (a non-zero exit code, an unknown exit status, a failure to start, or any failed outcome of
  a `claude` or `codex` hook, a failed Codex turn included); it returns a `failed` result, an output
  that does not match its declaration, or properties that cannot be saved (see Step output); its
  start checks fail (render error, missing variable, invalid task override or flat `model` or
  `effort` property of a `claude` or `codex` hook, blank queue name, failed target directory check);
  one of its own `when` expressions fails; it crashes; or one of its own hooks fails. The step and
  the remaining hooks do not run. A step whose `after` hook failed is not added to the passed steps.
- Postponement: a hook is postponed when its project directory is missing, one of its queues is
  held by another step, or its `cmd` process was killed by a signal Garage did not send. The task
  is postponed (see Processing delay); the step is not added to the passed steps. On the next pick
  the whole step run starts again from the first `before` hook, and the step itself runs again even
  if it had already succeeded before an `after` hook was postponed.
- Cancel event: the running hook process gets the signal; the task stays `ACTIVE`, the step is not
  passed and the hook's output properties are not saved. No further hook or step starts.
- Graceful stop: during a `before` hook, the hook finishes, the step does not start, and the task
  stays `ACTIVE`, logged as interrupted. During the step or an `after` hook, the step and its
  remaining `after` hooks finish and the result is saved.
- All status writes use the transactional rule of the runner: the fresh task is read and written
  only if it is still `ACTIVE`.

##### Start checks

When a task reaches a `claude`, `codex` or `cmd` step or hook, the runner checks it in this order
and stops at the first failure:

1. For a `claude` or `codex` step, resolve the task overrides and render the step prompt. For a
   `cmd` step, render the command. Then render the step queue names (see Execution queues). A
   failure makes the task `DRAFT` for the step and `CANCELLED` for a hook, except a flat `model` or
   `effort` task property, which makes the task `CANCELLED` for a step too (see Task overrides).
2. Check the project directory: it must exist and be a directory. If it does not exist, is not a
   directory, or cannot be accessed, the task is postponed. This applies to every step, with or
   without queues.
3. Check the target directory when the task has `git.target_worktree` (see Target worktree). A
   failure makes the task `CANCELLED` for a step and for a hook; it is not a postponement.
4. Lock the step queues. If a lock fails, the task is postponed.

A task that fails a check does not start the step and takes no queue locks. If the project
directory or the target directory disappears after the check, when the process is started, the
step fails and the task becomes `CANCELLED`.

A grouping step has no start checks: it renders nothing, does not check the project directory or
the target directory, takes no queue locks and is never postponed. A step skipped by its `when` has
no start checks either.

##### Execution queues

A workflow step can list execution queues (see Garage workflow). Steps that share a queue never run
at the same time.

- Each `queues` entry is rendered as a `minijinja` template with the same variables as the step
  prompt (see Template for prompts). A missing variable makes the task `DRAFT`. An entry that
  renders to a blank string (empty or whitespace only) makes the task `DRAFT` with an error naming
  the step and the entry. For a hook, both make the task `CANCELLED` (see Hook outcomes).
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
  stays locked after its step ends. A step with `after` hooks releases its locks when its process
  ends, before its `after` hooks run.
- Locks are per step and per hook. A hook takes and releases its own queue locks like a step.
  Between two steps of the same task, between two hooks, or between a hook and the step, another
  task may take the queue. The step's locks are not held across its hooks, and a busy queue is not
  waited for.

##### Step output

A step can declare the properties it returns in `output_properties` (see Garage workflow). A
`claude`, `codex` or `cmd` step or hook with output properties ends with one output object; Garage
checks it against the declaration and saves the returned properties in the task. A step without
output properties (or with an empty list) passes or fails by its exit code; its stdout is not
parsed. A grouping step ignores its output properties: it returns nothing and saves nothing.

```json
{
  "result": "success",
  "summary": "The pull request targets release/1.2.",
  "properties": {"git_target_branch": "release/1.2", "review": {"has_issues": true}}
}
```

- `result` is `success` or `failed`. `summary` is a string describing what the step did or why it
  failed: required for a `claude` or `codex` step, optional for a `cmd` step. `properties` holds the
  declared properties, nested by their dotted names: `review.has_issues` is returned as `{"review":
  {"has_issues": true}}`. No other key is allowed.
- A `success` result must contain every declared property, each with a value of its declared type
  (`string`, `boolean` or `number`), and no undeclared property, at every level. A `number` accepts
  integers and floats and is stored as returned (`3` stays `3`, `2.5` stays `2.5`). Garage checks
  this itself for both executors.
- A `failed` result may omit `properties`; properties in it are ignored.
- A `claude` step reads the object from `structured_output` of the final `result` event of the
  Claude Code event stream (see Step execution). A `codex` step reads it from Codex's final message,
  the text of the last `agent_message` item of the Codex event stream, parsed as one JSON document.
  A `cmd` step prints the object on its stdout and writes its logs to stderr; after exit code 0 its
  whole stdout is parsed as one JSON document, which must be an object. Whitespace around it, blank
  lines included, is ignored; any other text (a log line, a second object) is invalid.
- The outcome is decided only after the process succeeds: a non-zero exit code, a signal, an unknown
  exit status or a failure to start is handled as for any step, and the object is not read. After
  exit code 0, a `failed` result or an output that does not match the declaration (no object, a
  missing or undeclared property, a value of another type) fails the step like a failed process: the
  task becomes `CANCELLED`, for a step and for a hook, the step is not added to the passed steps and
  no property is saved. A `claude` step that exits with code 0 without `structured_output` fails,
  and so does a `codex` step without a final message or whose final message is not one JSON object.
- On `success` the properties are saved right after the step or hook process ends, before the next
  hook, `when` or step, so they see them within the same step run. They are written into the fresh
  task properties in the transaction of the runner, only while the task is `ACTIVE`; if it is no
  longer `ACTIVE`, nothing is saved and the task is left as it is.
- Each property is written like `garage tasks set-property` writes its key: missing objects on the
  path are created, an existing final key is replaced whatever its value, all other keys at every
  level are kept, and a task without properties gets a properties object. A stored flat key
  containing dots (e.g. `"review.has_issues"`) stays a separate key. Unlike `set-property`, values
  keep their declared type: a `boolean` is stored as a JSON boolean, a `number` as a JSON number.
  A returned `git.target_worktree` is resolved against the project directory and stored as a
  normalised absolute path, like any save of it (see Target worktree).
- The save fails like `set-property` fails: when a stored value on the path, other than the final
  key, exists and is not an object (e.g. `{"review": "x"}` for `review.has_issues`), the stored
  properties are not an object, a returned `git.target_worktree` is blank or holds a NUL character,
  or a returned `claude.model`, `claude.effort`, `codex.model` or `codex.effort` is blank. Then no
  property is saved, the step or hook fails and the task becomes `CANCELLED`.
- A cancel event saves no property: the step or hook is interrupted as usual. A graceful stop lets
  it finish and saves its properties.

##### Processing delay

- Each task has a `next_process_at` time. A new task gets its creation time.
- A task is postponed when the project directory of its step or hook cannot be found or a queue
  lock fails (see Start checks), or when the command of a `cmd` step or hook is killed by a signal
  Garage did not send (see Step execution). The runner then sets its `next_process_at` to now + 30
  seconds and changes nothing else: the task stays `ACTIVE`, and status, passed steps, target step,
  properties, name, and project are kept.
- A postponed task is picked again at the first poll at or after its `next_process_at` and runs the
  start checks again. A task postponed after a killed command runs the same step again. A postponed
  step run starts again from its first `before` hook.
- `next_process_at` is never set from the CLI. `tasks update` and `tasks set-property` keep it, also
  when `tasks update` changes the status: a postponed task set to `DRAFT` and back to `ACTIVE` still
  waits until its `next_process_at`.

##### Task properties

Each task carries free-form JSON properties. Workflow authors use them as prompt template variables
(see Template for prompts), and they hold the executor settings (`claude` and `codex`, see Task
overrides) and the `git` key. The workflow can set default properties for all tasks (see Default
properties).

- `tasks add --properties` sets the initial properties; `tasks update --properties` replaces the
  whole object. Steps and hooks add the properties they return (see Step output).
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
- The top-level `git` key is Garage's own too: when present, it is an object whose only allowed key
  is `target_worktree` (see Target worktree). An empty object (`{"git": {}}`) is allowed.
  `--properties` with any other `git` value fails with an error naming the key, without creating or
  changing the task. `set-property` with a key whose first part is `git` fails unless the key is
  exactly `git.target_worktree` and the value is valid, so `--key git`, `--key git.branch`,
  `--key git.target_worktree.x` and a blank `--key git.target_worktree` value fail. `git` as a
  nested key (e.g. `{"a": {"git": 1}}`) is an ordinary property.
- The top-level `claude` and `codex` keys are Garage's own too: when present, each is an object
  whose only allowed keys are `model` and `effort`, each a non-blank string (see Task overrides). An
  empty object (`{"claude": {}}`) is allowed. `--properties` with any other `claude` or `codex`
  value fails with an error naming the key, e.g. `invalid 'claude.sandbox': 'claude' may hold only
  'model' and 'effort'`, without creating or changing the task. `set-property` with a key whose
  first part is `claude` or `codex` fails unless the key is exactly `<executor>.model` or
  `<executor>.effort` and the value is non-blank, so `--key claude`, `--key claude.sandbox`, `--key
  codex.model.x` and a blank `--key codex.effort` value fail. `claude` and `codex` as nested keys
  are ordinary properties, except under a step name (see Task overrides).
- The flat top-level `model` and `effort` keys are no longer supported: `--properties` with either
  of them fails with an error pointing to the new key (`'model' is no longer supported, use
  'claude.model'`), and so does `set-property` with a key whose first part is `model` or `effort`.
- Properties stored before these rules are kept as is: a stored top-level `garage` key stays in the
  properties but is ignored for templates, a flat key containing dots (e.g. `"specs.proposal_path"`)
  stays a single top-level key that `set-property` keeps, and other keys stored under `git` (e.g.
  `{"git": {"branch": "main"}}`) are kept by `set-property` and output properties, which check only
  what they write. A stored flat `model` or `effort`, at the top level or under a step name, is kept
  too: it is not a template variable, it makes the start check of a `claude` or `codex` step fail
  (see Task overrides), and `cmd` and grouping steps ignore it.

##### Task overrides

The task properties can override the model and effort of the `claude` and `codex` steps. Model and
effort settings follow one schema wherever they appear: an executor key, `claude` or `codex`,
holding an object with the optional keys `model` and `effort`. Each value is any non-blank string,
passed to the CLI exactly as written. An empty object sets nothing.

```json
{
  "claude": {"model": "claude-fable-5-1"},
  "codex": {"effort": "low"},
  "review": {"claude": {"effort": "max"}},
  "implement": {"codex": {"model": "gpt-5.5"}}
}
```

- The schema appears in three places: `[properties]` in the workflow (defaults, see Default
  properties), the top level of the task properties (overrides for every step of the task), and
  under a step name in the task properties (`<step>.claude` and `<step>.codex`, overrides for that
  step only). Per-step overrides take priority over the top-level ones.
- A `claude` step reads only `claude` settings and a `codex` step only `codex` settings. Overrides
  do not apply to `cmd` and grouping steps: they neither change the command nor make the task
  `DRAFT` when such a step runs. `<step>.codex` has no effect and is not checked while the step is a
  `claude` step, and the other way round, so a task keeps working after a reload that changes the
  executor of a step.
- The model of a `claude` step is resolved with this priority, highest first: task property
  `<step>.claude.model`, task property `claude.model`, the step's `model` in `[steps.claude]`,
  `claude.model` in the workflow `[properties]`, the built-in default `claude-opus-5-5`. The effort
  is resolved the same way from the `effort` keys, with the built-in default `xhigh`.
- The model of a `codex` step is resolved with this priority, highest first: task property
  `<step>.codex.model`, task property `codex.model`, the step's `model` in `[steps.codex]`,
  `codex.model` in the workflow `[properties]`. If none is set, Garage passes no model and Codex
  uses its own configuration. The effort is resolved the same way from the `effort` keys; if none is
  set, Garage passes no effort.
- Model and effort are resolved independently. A hook is resolved with its own step name, e.g.
  `<hook>.claude.model`.
- Garage keeps no list of models or efforts for either executor. A model or effort the CLI does not
  know (e.g. `claude-opus-6-0`, `turbo`) is passed as written; the CLI, not Garage, decides whether
  it exists, and a value it rejects fails the step like any failed process: the task becomes
  `CANCELLED`, for a step and for a hook.
- The top-level `claude` and `codex` keys are checked on every write of the task properties (see
  Task properties). Storage does not know step names, so `<step>.claude` and `<step>.codex` are
  checked when the step runs. When a `claude` or `codex` step or hook starts, the runner checks the
  settings that apply to it: the top-level key of its executor and `<step>.<executor>`. A value that
  is not an object, a key other than `model` and `effort`, or a blank or non-string value is an
  invalid override, with an error naming the key, e.g. `invalid 'review.claude.effort': expected a
  non-blank string, got ""`. It makes the task `DRAFT` for a step and `CANCELLED` for a hook.
- The flat `model` and `effort` keys are not supported. When a `claude` or `codex` step or hook
  starts, a flat `model` or `effort` stored at the top level of the task properties or under its own
  step name fails its start check with an error pointing to the new key, e.g. `'review.model' is no
  longer supported, use 'review.claude.model'` or `'model' is no longer supported, use
  'claude.model'`. The task becomes `CANCELLED`, for a step and for a hook. A `cmd` or grouping step
  of the same task is not affected.
- Executor settings are not template variables or `when` variables: the top-level `claude` and
  `codex` keys of the task properties and of `[properties]` are left out of the variables, and
  `<step>.claude` and `<step>.codex` are left out of the `<step>` object for every step name of the
  workflow. The rest of a `<step>` object stays a variable.
- The permission mode and the sandbox cannot be overridden. `permission_mode` and `sandbox` keys in
  the task properties, top-level or under a step name, are ordinary properties and template
  variables: they neither change the mode nor make the task `DRAFT`. Under `claude` or `codex` they
  are invalid keys.

##### Target worktree

The `git.target_worktree` task property holds the directory of the task's git worktree. A task
without it runs every step and hook in the project directory. When it is set, every `claude`,
`codex` and `cmd` step and hook of the task, dependencies, the target step and hooks alike, runs in
that directory instead. Garage never creates or removes a worktree or its directory, whatever the
executor and outcome, and does not check that the directory is a git worktree.

```json
{"git": {"target_worktree": "/work/wt-7"}}
```

- `git.target_worktree` is a non-blank string (not empty or whitespace only) without a NUL
  character. `null`, a number, a boolean, an array or an object is invalid.
- A value that does not start with `/` is relative and is resolved against the task's project
  directory, as if the project directory were the current directory: `./.claude/worktrees/x/` in
  project `/p` means `/p/.claude/worktrees/x`, and `~/wt` means `/p/~/wt` (`~`, environment
  variables and symlinks are not resolved).
- Every resolved path, and every absolute value, is normalised lexically, without touching the file
  system: repeated `/` are collapsed, `.` segments are removed, each `..` segment removes the
  segment before it (a `..` at the root stays at the root), and a trailing `/` is removed.
  `/work//wt/./a/../b/` becomes `/work/wt/b`; an absolute value that is already normalised is kept
  unchanged.
- The value is stored resolved and normalised however it is saved: `tasks add --properties`,
  `tasks update --properties`, `tasks set-property --key git.target_worktree`, or the output
  properties of a step or hook. When `tasks update` changes both `project_id` and `properties`, a
  relative value is resolved against the directory of the new project; a `tasks update` that
  changes only `project_id` keeps the stored value. Task output shows the stored absolute path.
- The directory is read from the fresh task properties as stored when the step or hook starts,
  merged with the workflow default properties, the same read as for templates. A step or hook that
  returns `git.target_worktree` as an output property, or sets it with `garage tasks set-property`,
  moves every step and hook that starts after it into that directory, including later hooks and the
  step of the same step run. A running step or hook keeps the directory it started in.
- A default from `[properties]` is never stored, so a relative default is resolved against the
  task's project directory each time a step or hook starts.
- `git.target_worktree` stays an ordinary template variable (`{{ git.target_worktree }}`) and `when`
  variable. It holds the merged value as it is: the stored absolute path, or the default as written
  in `[properties]`.

**Claude worktrees.** A directory is a Claude worktree when its normalised path is
`<project directory>/.claude/worktrees/<name>`: the path starts with the project directory and then
`.claude/worktrees`, compared segment by segment, and `<name>` is the rest of the path. It is
recognised by its text alone, whether or not the directory exists yet, with the project directory
of the task when the step or hook starts. `<name>` must be a valid worktree name: at most 64
characters, no leading `-`, `/`-separated segments of letters, digits, dots, underscores and
dashes, no `.` or `..` segment, no `.git` segment, no `..`, and no trailing `.` or `.lock`.
Otherwise, and for `<project directory>/.claude/worktrees` itself, the directory is an ordinary
directory.

- For a Claude worktree, a `claude` step or hook runs Claude Code in the project directory with
  `-w <name>` (e.g. `-w feat/x` for `/p/.claude/worktrees/feat/x`). Claude Code creates the worktree
  if it is missing.
- For any other directory, a `claude` step or hook starts Claude Code inside that directory, without
  `-w`.
- A `codex` or `cmd` step or hook runs inside the directory in both cases, without `-w` or any other
  special handling, so a Claude worktree that does not exist yet fails a `codex` or `cmd` step.
  Garage never passes the `--worktree` option of Codex.

**Target directory check.** It is the third start check (see Start checks) of every `claude`,
`codex` and `cmd` step and hook, after the project directory check and before the queues are locked.
It runs only for a step or hook that starts a process: a grouping step and a step or hook skipped by
its `when` do not check the directory. It fails when the merged `git.target_worktree` is present but
is not a non-blank string without a NUL character (a value stored before these rules), or when the
directory is not a Claude worktree used with `-w` and does not exist, is not a directory or cannot
be accessed. A `claude` step or hook that passes `-w` does not require the worktree directory to
exist. A failed check fails the step or hook, starts no process, takes no queue locks, and makes the
task `CANCELLED`, for a step and for a hook. Its error is the outcome of the step or hook finish
line, followed by the usual `finished, now CANCELLED: ... failed` line:

- `git.target_worktree '<path>' does not exist`
- `git.target_worktree '<path>' is not a directory`
- `git.target_worktree '<path>' cannot be accessed: <error>`
- `invalid 'git.target_worktree': expected a non-blank string, got <value as JSON>`

A missing project directory still postpones the task before the target directory is checked.

##### Logging

The server logs task lifecycle, step lifecycle and hook lifecycle lines. Each line starts with its
timestamp (UTC, RFC 3339 with microseconds, e.g. `2026-12-14T13:22:24.789922Z`) followed by a
space. Lines go to the server stderr (see Terminal output) and, when `GARAGE_LOG_DIR` is set, to the
log files of their task (see Task log files). `<task>` is
`task <id> '<name>'` or `task <id>` when the task has no name. `<outcome>` is the result of the
step or hook: `success`, `exit code <n>`, `signal <n>`, `unknown exit status`, `interrupted`,
`failed result` for a `failed` output object, `invalid output: <error>` for an output that does
not match the declaration, `failed to save properties: <error>` for returned properties that cannot
be saved, `turn failed: <error>` for a failed Codex turn, or the error text. In hook lines `<step>`
is the step that lists the hook; for a nested hook, it is the hook that lists it.

- Task run starts: `<task>: started, target step '<target>'`.
- Step starts: `<task>: step '<step>' started`.
- Step finishes: `<task>: step '<step>' finished: <outcome>`. It is logged when the step itself
  ends, before its `after` hooks run. For a step or hook that returns properties, the finish line is
  logged after the properties are saved, so a failed save shows as its outcome.
- Step summary: a block (see Blocks) with the header `<task>: step '<step>' summary`, or
  `<task>: hook '<hook>' of step '<step>' summary` for a hook, and the summary as its text. It is
  logged right before the finish line of a step or hook with output properties whose output object
  has a summary, for every executor and for both `success` and `failed` results. A blank summary
  logs nothing.
- Step skipped: `<task>: step '<step>' skipped: condition '<expression>' is false`.
- Step condition error: `<task>: step '<step>' condition '<expression>' failed: <error>`.
- Step crashes: `<task>: step '<step>' crashed`.
- Hook starts: `<task>: hook '<hook>' of step '<step>' started`.
- Hook finishes: `<task>: hook '<hook>' of step '<step>' finished: <outcome>`.
- Hook skipped: `<task>: hook '<hook>' of step '<step>' skipped: condition '<expression>' is
  false`.
- Hook condition error: `<task>: hook '<hook>' of step '<step>' condition '<expression>' failed:
  <error>`.
- Hook crashes: `<task>: hook '<hook>' of step '<step>' crashed`.
- Step finishes, result discarded: `<task>: step '<step>' finished: <outcome>, task changed during
  the run, result discarded`.
- Result cannot be saved: `<task>: <line>, failed to save the result after <n> attempts: <error>`,
  where `<line>` is the step or hook finish line, or the step skipped line, without `<task>: `.
- Save retry: `<task>: <line>, failed to save (attempt <i>/<n>): <error>`.
- Claude progress: every `claude` step and hook logs Claude's messages as they arrive, instead
  of printing its output after the step. `<unit>` is `step '<step>'`, or
  `hook '<hook>' of step '<step>'` for a hook, so each line names its task and step.
    - Text message: a block (see Blocks) with the header `<task>: <unit>` and the text of a `text`
      content block of an `assistant` event, one block per content block.
    - Tool call: `<task>: <unit> claude tool: <tool> <input>`, where `<input>` is the tool input as
      compact JSON, cut to 200 characters followed by `...`. It is written to the task log files
      only, never to the terminal (see Terminal output).
    - A stdout line that is not a JSON object is logged as a text message; other events (the
      system, user and result events) log nothing.
    - Claude stderr: `<task>: <unit> claude stderr: <line>`, one log line per non-blank line.
- Codex progress: every `codex` step and hook logs Codex's events as they arrive, with the same
  `<unit>` as Claude progress.
    - Message: a block (see Blocks) with the header `<task>: <unit>` and the text of a completed
      `agent_message` item, the final one included (for a step with output properties it holds the
      output object as JSON).
    - Tool call: `<task>: <unit> codex tool: <type> <input>`, logged once per item when it starts
      (or when it completes, if it never started) for every item other than a message, reasoning,
      to-do list or error, e.g. `codex tool: command_execution {"command":"bash -lc ls"}`. `<type>`
      is the item type and `<input>` is the item as compact JSON without its `id`, `type`, `status`,
      `aggregated_output`, `exit_code`, `result` and `error`, cut to 200 characters followed by
      `...`. It is written to the task log files only, never to the terminal (see Terminal output).
    - Error: `<task>: <unit> codex error: <line>` for an `error` event, an `error` item and the
      error of a `turn.failed` event, one log line per non-blank line of its message. Codex reports
      the error of a failed turn only in its event stream.
    - A stdout line that is not a JSON object is logged as a message; other events (thread and turn
      starts, completed turns, reasoning, to-do lists) log nothing.
    - Codex stderr: `<task>: <unit> codex stderr: <line>`, one log line per non-blank line, so an
      error about a rejected model or effort reaches the log whichever stream Codex writes it to.
- Command output header: `<task>: step '<step>' cmd output`, or
  `<task>: hook '<hook>' of step '<step>' cmd output` for a hook. It is followed by the stdout and
  then the stderr of the command, as they are, without timestamps (see Step execution).
- Target step passed: `<task>: finished, now FINISHED: target step '<target>' passed`.
- Step failed: `<task>: finished, now CANCELLED: step '<step>' failed` for a failed `claude`,
  `codex` or `cmd` step process; `<task>: finished, now DRAFT: step '<step>' failed` for a failed
  start check or condition error of the step.
- Step crashed: `<task>: finished, now DRAFT: step '<step>' crashed`.
- Hook failed (any failure except a crash): `<task>: finished, now CANCELLED: hook '<hook>' of step
  '<step>' failed`.
- Hook crashed: `<task>: finished, now CANCELLED: hook '<hook>' of step '<step>' crashed`.
- Status changed during the run: `<task>: finished, now <STATUS>: status changed during step
  '<step>'`, or `... status changed during hook '<hook>' of step '<step>'` when the change is
  found after a hook.
- Server stopped during the step: `<task>: stopped, still ACTIVE: step '<step>' interrupted`. It is
  also logged when a graceful stop ends a step run after a `before` hook, before the step starts.
- Server stopped during a hook: `<task>: stopped, still ACTIVE: hook '<hook>' of step '<step>'
  interrupted`.
- Command killed by a signal Garage did not send: `<task>: stopped, still ACTIVE: step '<step>'
  killed by a signal, postponed`, or `<task>: stopped, still ACTIVE: hook '<hook>' of step
  '<step>' killed by a signal, postponed` for a hook.
- Hook postponed after the step run has started: `<task>: stopped, still ACTIVE: hook '<hook>' of
  step '<step>' postponed`.
- Step postponed by its start checks after its `before` hooks ran: `<task>: stopped, still ACTIVE:
  step '<step>' postponed`.

The task start line and the step start line are logged when the first process of the step run
starts (the first hook or the step that passes its start checks), when the step is skipped, or when
the step run fails before any process starts. Skipped hooks and grouping hooks before that point
are logged right after these lines. A step run postponed before anything started logs nothing: a
postponement then does not start a task run and does not end one, and no task start line and no
step start line are logged for the postponed attempt. They are logged when the step run actually
starts after the start checks pass.

A grouping step logs the usual step start line and `step '<step>' finished: success`, without an
output header. A grouping hook logs its hook start line and `hook '<hook>' of step '<step>'
finished: success`.

A task run starts when the server begins the first step of a task and ends when the target step
passes, a step or hook fails or crashes, the task status changes during a step run, the server
stops during a step run, a command is killed by a signal, or a step run is postponed after it has
started. A dependency that passes, including a grouping step or a step skipped by its `when`, does
not end the run; the next step continues the same run without a new task start line. After a
restart, the first step of an active task begins a new run. A discarded result or a result that
cannot be saved does not end the run.

**Blocks.** An agent message (a Claude text message or a Codex message) and a step or hook summary
are logged as one block:

1. the header line, with the usual timestamp: `<task>: <unit>` for a message, without a `claude:`
   or `codex:` suffix, and `<task>: <unit> summary` for a summary;
2. one empty line;
3. the text as the agent wrote it, line breaks and indentation kept, with leading and trailing blank
   lines removed;
4. one empty line.

```
2026-12-14T13:31:04.326248Z task 90 'x': step 'apply'

Writing `UserSkillGrpcServiceTest` (task 1.4) now.

```

A message whose text is blank (empty or whitespace only) logs nothing. A block is logged as one
event and written in one piece to the terminal and to the task log file, so the lines of another
task are never interleaved with it.

**Terminal output.** `garage run` writes every line to its stderr, with the timestamp dimmed unless
the `NO_COLOR` environment variable is set, except:

- `claude tool` and `codex tool` lines, which are not printed at all; they reach only the task log
  files;
- the stdout of a `cmd` step or hook, which is printed to the server stdout, and its stderr, which
  is printed to the server stderr, both as they are, without timestamps.

`claude stderr`, `codex stderr` and `codex error` lines, the error of a failed Codex turn included,
are printed like other lines, one prefixed line per non-blank line.

**Task log files.** When `GARAGE_LOG_DIR` is set and not empty, every line that belongs to a task is
also written to the log files of that task in that directory: the lines printed to the terminal for
the task, in the same format and with the same timestamp but without colours, the `claude tool` and
`codex tool` lines hidden from the terminal, and the command output header with the stdout and
stderr of `cmd` steps and hooks (a newline is added when an output does not end with one). Lines
that belong to no task (e.g. `server started`, `workflow '<path>' loaded`, workflow reload errors,
`failed to read tasks`) are printed to the terminal only. Without `GARAGE_LOG_DIR`, or with an
empty value, no log file is written.

- A log file is named `<task_id>_r<nnnnn>.log`, where `<nnnnn>` is the rotation number as five
  digits starting at `00000`: `90_r00000.log`, `90_r00001.log`, ... for task 90. Files are written
  and rotated by `flexi_logger` (`Naming::NumbersDirect`).
- Rotation: when the current file of a task has grown past 10 MiB (10,485,760 bytes), the next line
  of the task goes to the file with the next number. A line or block is never split between files,
  so a file can pass 10 MiB by at most one line or block.
- Files are appended to: after a server restart the lines of a task continue in its file with the
  highest existing number, rotating as usual.
- Garage never deletes, truncates or overwrites a log file: not on rotation, not when the server
  starts, stops or reloads the workflow, and not when a task finishes, is cancelled or changes in any
  other way.
- A relative `GARAGE_LOG_DIR` is resolved against the current directory of the server. A missing
  directory is created, parent directories included, when a task first logs a line.
- A file of a task is opened when the task logs its first line in a step run and closed when the
  step run ends.
- A failure to create the directory or to open or write a log file does not fail, postpone or change
  any task and does not stop the server: the lines are still printed to the terminal, and
  `<timestamp> task <id>: failed to write the log file in '<dir>': <error>` is printed to the server
  stderr once per step run. The next step run of the task tries again.

##### Step execution

Each step has at most one executor: `claude`, `codex` or `cmd` (see Garage workflow). A step without
an executor is a grouping step.

**`claude` step.** The server renders the step's prompt template via `minijinja` with the task
properties merged with the workflow default properties as template variables (see Template for
prompts) and passes the result to the executor. The executor runs Claude Code in non-interactive
mode with the step's permission mode (`--permission-mode <mode>`, `auto` unless the step sets
`permission_mode`) in the task's working directory (see Target worktree): the project directory, the
project directory with `-w <name>` for a Claude worktree, or the directory in `git.target_worktree`.
It uses the model and effort resolved for the step (see Task overrides), passed with `--model` and
`--effort`. Every `claude` step runs with `--output-format stream-json --verbose`: Claude Code
writes one JSON event per line, and Garage logs Claude's text messages and tool calls as they arrive
(see Logging). For a step with output properties Garage builds a JSON Schema from the declaration
and passes it with `--json-schema` (see Output schema). The model is passed to Claude Code exactly
as written (no case change, trimming, or aliasing); Claude Code, not Garage, decides whether it
exists. The effort is passed the same way: any non-blank string, e.g. `Max` or `turbo`, reaches
Claude Code unchanged. A step whose model or effort Claude Code rejects fails like any other failed
step, and a hook like any other failed hook; Claude Code's error is logged as Claude stderr. The
permission mode is passed the same way, exactly as written; a step whose permission mode Claude Code
rejects fails like any other failed step, and a hook like any other failed hook. A `claude` hook
runs with the permission mode of its own step, not of the step that lists it. Without output
properties, exit code 0 is success; any other outcome (a non-zero exit code, a signal, an unknown
exit status, or a failure to start, including a project or target directory that disappeared after
the start checks) fails the step and makes the task `CANCELLED`, keeping its passed steps, like a
failed `cmd` step. With output properties, exit code 0 is not enough: the output object in
`structured_output` of the final `result` event decides the outcome, and a missing object fails the
step (see Step output). This applies to every `claude` step, as a dependency or as the target step,
with or without hooks. Its output is not printed after the step.

**Output schema.** The schema passed with `--json-schema` is an object that requires `result` (a
string, `success` or `failed`) and `summary` (a string) and allows no other key. Its optional
`properties` object requires every declared property and allows no other one; a dotted name becomes
a nested object schema with the same rules, and each property has its declared type and its
`description`, if any. The schema has no `oneOf`, `anyOf` or `allOf` at the top level, which Claude
Code rejects, so it cannot require `properties` for a `success` result: Garage checks that itself.
The schema passed to Codex is strict, as Codex structured output requires: every key of every object
is required and no other key is allowed, so `result`, `summary` and `properties` are all required,
and so is every declared property at every level, also for a `failed` result, whose properties
Garage ignores.

**`codex` step.** The server renders the step's prompt template with the same variables as a Claude
prompt and runs OpenAI Codex in non-interactive mode: `codex exec --json --skip-git-repo-check
--sandbox <sandbox> -c approval_policy="never"`, followed by `--model <model>` and `-c
model_reasoning_effort="<effort>"` when they are resolved (see Task overrides), `--output-schema
<file>` for a step with output properties, and `-` to read the prompt from stdin.

- Codex runs on the login stored by `codex login` (the ChatGPT subscription): Garage starts the
  `codex` binary, which uses and refreshes that login, and calls no OpenAI API itself. Garage
  removes `CODEX_API_KEY` from the environment of the Codex process, because `codex exec` prefers it
  to the stored login; every other variable of the server's environment is inherited unchanged.
  Garage does not check the login: Codex reports a missing login and the step fails.
- Codex never waits for a human: it runs with the approval policy `never`.
- The sandbox is the step's `sandbox`, `workspace-write` by default, passed exactly as written.
  `workspace-write` keeps `.git` read-only, so a step that commits needs `danger-full-access`.
- The model, effort and sandbox are passed exactly as written. The effort is quoted as a TOML string
  in the `-c` override, so it reaches Codex unchanged. Codex, not Garage, decides whether they
  exist. A value Codex rejects fails the step, whether Codex exits with a non-zero code or reports a
  failed turn; the task becomes `CANCELLED`, never `DRAFT`.
- Codex runs in the task's working directory (see Target worktree): the directory in
  `git.target_worktree`, or the project directory. `--skip-git-repo-check` lets it run in a
  directory that is not a git repository.
- Codex writes one JSON event per line on its stdout, and Garage logs its messages, tool calls and
  errors as they arrive (see Logging). Its output is not printed after the step.
- For a step with output properties Garage writes the strict output schema (see Output schema) to a
  temporary file passed with `--output-schema` and removed after the step, and reads the output
  object from Codex's final message (see Step output).
- Without output properties, exit code 0 is success unless the turn failed. With output properties,
  after exit code 0 the output object decides the outcome. A non-zero exit code, a signal, an
  unknown exit status, a failure to start (including a missing `codex` binary or a project or target
  directory that disappeared after the start checks), a `turn.failed` event, a `failed` result or an
  invalid output fails the step and makes the task `CANCELLED`, keeping its passed steps.
- A cancel event sends the signal to the Codex process and leaves the task `ACTIVE` (interrupted),
  although Codex then exits with code 1. A graceful stop lets a running `codex` step finish and
  saves its result. A crash makes the task `DRAFT`, as for a `claude` step.

**`cmd` step.** The server renders the `cmd` template with the same variables as a Claude prompt.
Rendered values are inserted as they are, without shell escaping. The executor runs the rendered
command through the system shell (`/bin/sh -c <command>`), so shell syntax and the server's
environment variables work: `echo "Hello, \"$ENV_GREETING\"!"` prints the value of `ENV_GREETING`.
The command runs with the project directory as its working directory, so
`cmd = "./scripts/greeting.sh"` runs `<project directory>/scripts/greeting.sh`; when the task has
`git.target_worktree`, it runs inside that directory instead (see Target worktree). It gets no input
on stdin. Task overrides are ignored. After the command ends, its stdout is printed
to the server stdout and its stderr to the server stderr, under the command output header, and both
are written to the task log files (see Logging); nothing is logged when both are empty. Output is
not streamed while the command runs.

- Exit code 0 is success: the step passes as described in Garage runner. For a step with output
  properties, its stdout must then hold a valid `success` output object (see Step output).
- A non-zero exit code, an unknown exit status, or a failure to start the command (including a
  project or target directory that disappeared after the start checks) makes the task `CANCELLED`,
  keeping its passed steps.
- A command killed by a signal Garage did not send leaves the task unchanged and postpones it by
  30 seconds (see Processing delay); the same step runs again later.
- A cancel event stops the command and leaves the task `ACTIVE` (interrupted); a graceful stop waits
  for the command to finish and saves its result. A crash makes the task `DRAFT`, as for a
  `claude` step. The result is saved with the same transactional rules as a `claude` step.

A `claude`, `codex` or `cmd` step that runs as a hook has the same executor, but every failure of it
makes the task `CANCELLED` (see Hook outcomes).

**Grouping step.** When the runner reaches a grouping step, all its dependencies have passed. The
step completes at once without starting any process: after its `after` hooks succeed it is added to
the passed steps, and the task becomes `FINISHED` if it is the target step, otherwise it stays
`ACTIVE`. A grouping step used as a hook completes at once and counts as succeeded.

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
    - `properties` - (opt) task properties, must not have a top-level `garage`, `model` or `effort`
      key, a top-level `git` key must hold only a valid `target_worktree` (see Target worktree), and
      top-level `claude` and `codex` keys must hold only non-blank `model` and `effort` strings (see
      Task overrides)
-
`garage tasks update --id ? --project_id ? --name ? --target_step ? --passed_steps [] --properties {}`
    - `id` - (required) update task by its ID
    - `project_id` - (opt) update task project if present
    - `name` - (opt) update task name if present
    - `target_step` - (opt) update task target step if present
    - `passed_steps` - (opt) replace task passed steps with a JSON array of step names if present
    - `status` - (opt) current status of the task (DRAFT,ACTIVE,FINISHED,CANCELLED)
    - `properties` - (opt) replace task properties if present, under the same rules as for
      `tasks add`; a relative `target_worktree` is resolved against the new project when
      `project_id` is given too
- `garage tasks set-property --id ? --key ? ?` - sets one task property, keeping the others
    - `id` - (required) update task by its ID
    - `key` - (required) key of the property, dots separate nested object keys (e.g.
      `specs.proposal_path`), the first part must not be `garage`, `model` or `effort`, a key whose
      first part is `git` must be exactly `git.target_worktree`, and a key whose first part is
      `claude` or `codex` must be exactly `<executor>.model` or `<executor>.effort` with a non-blank
      value
    - last positional argument - (required) value of the property, stored as a string

Task output (`tasks get`, `tasks add`, `tasks update`, `tasks set-property`) shows the task
properties in the `properties` field. It shows only the task's own properties, without the workflow
default properties, and `git.target_worktree` as the stored absolute path. It shows `next_process_at` as a Unix timestamp in seconds, like `created_at`.

##### Environment variables

All environment variables are read by `garage-cli` and passed to libraries as configuration structs.

- `GARAGE_DB_URL` - (default `sqlite://garage.db`) sqlite db url.
- `GARAGE_DB_MAX_CONNECTIONS` - max connections for reading sqlite db.
- `GARAGE_RUNNER_INTERVAL` - (default `10`) interval of polling tasks in seconds.
- `GARAGE_RUNNER_CONCURRENCY` - (default `5`) maximum number of tasks to run simultaneously.
- `GARAGE_LOG_DIR` - (opt) directory of the task log files (see Logging), absolute or relative to
  the current directory of the server. When it is missing or empty, no log file is written.

#### Garage executor

Runs a step process in the working directory given with each request, separately from the project
directory, and returns its stdout, stderr and exit status. A cancel
handle sends `SIGINT` or `SIGTERM` to the started process. On request it also sends each line of
stdout and stderr to the caller as the line arrives.

- Claude request: runs Claude Code in non-interactive mode with `--output-format stream-json
  --verbose`, the permission mode (`--permission-mode`, `auto` by default), the model, the effort (a
  free-text string), optional Claude worktree name (`-w`, passed only for a Claude worktree) and
  optional JSON Schema (`--json-schema`), and passes the prompt on stdin.
- Codex request: runs `codex exec --json --skip-git-repo-check` with the sandbox (`--sandbox`,
  `workspace-write` by default), the approval policy `never`, the optional model (`--model`), the
  optional effort (`-c model_reasoning_effort=...`) and the optional output schema, written to a
  temporary file passed with `--output-schema` and removed when the process ends. It passes the
  prompt on stdin (`-`), removes `CODEX_API_KEY` from the environment and inherits the rest. It
  never passes `--worktree`.
- Command request: runs `/bin/sh -c <command>` with stdin closed, inheriting the environment.

Library: `garage-executor`

#### Garage workflow

Receives workflow TOML configuration and returns parsed and valid model.

Library: `garage-workflow`

Input: TOML config of the workflow\
Output: Workflow model

The workflow file has `[[steps]]` and an optional `[properties]` block. Each step names its executor
in its own block, `[steps.claude]`, `[steps.codex]` or `[steps.cmd]`; a step with none of these
blocks is a grouping step. A step can list hooks in `before` and `after`, conditions in `when`, and
the properties it returns in `output_properties`.

```toml
[[steps]]
name = "implement_prd"
dependencies = ["prd"]

[steps.claude]
model = "claude-opus-5-5"
effort = "medium"
permission_mode = "acceptEdits"
prompt = "/implement-prd {{ prd_path }}"

[[steps]]
name = "implement"
dependencies = ["prd"]
output_properties = ["commit_sha"]

[steps.codex]
prompt = "Implement {{ prd_path }} and commit the change."
effort = "high"
sandbox = "danger-full-access"

[[steps]]
name = "checkout"

[steps.cmd]
cmd = "git checkout {{ target_branch }}"

[[steps]]
name = "fast_development"
dependencies = ["prd", "implement_prd", "verify_quality"]

[[steps]]
name = "review_spec"
before = ["prepare_environment", "checkout_branch", "detect_spec"]
when = ["spec.exists == 'true'"]
after = ["log_changes", "verify_review"]

[steps.claude]
prompt = "/review-spec {{ spec_file }}"

[[steps]]
name = "detect_spec"

[steps.cmd]
cmd = """
if [ -f '{{ spec_file }}' ]; then found=true; else found=false; fi
garage tasks set-property --id {{ garage.task_id }} --key spec.exists "$found" > /dev/null
"""

[[steps]]
name = "create_worktree"
output_properties = ["git.target_worktree"]

[steps.cmd]
cmd = """
set -e
git worktree add '../wt-{{ garage.task_id }}' >&2
jq -nc --arg dir "../wt-{{ garage.task_id }}" '{result: "success", properties: {git: {target_worktree: $dir}}}'
"""

[[steps]]
name = "resolve_target_branch"

[[steps.output_properties]]
name = "git_target_branch"
description = "Branch the pull request is merged into"

[[steps.output_properties]]
name = "review.has_issues"
type = "boolean"

[steps.claude]
prompt = "Resolve the branch that the pull request {{ github_pull_request_url }} targets."

[[steps]]
name = "resolve_with_cmd"
output_properties = ["git_target_branch"]

[steps.cmd]
cmd = """
set -e
branch=$(gh pr view '{{ github_pull_request_url }}' --json baseRefName --jq .baseRefName)
jq -nc --arg branch "$branch" '{result: "success", properties: {git_target_branch: $branch}}'
"""
```

Step keys (any other key, including the step-level `prompt`, `model` and `effort` of earlier
versions, is rejected):

- `name` (required) - a step named `claude` or `codex` is a validation error naming the step,
  reported together with the other workflow violations, because those top-level property keys hold
  executor settings (see Task overrides).
- `dependencies` (opt, default empty) - list of step names that must pass before this step runs.
  Unknown step names and dependency cycles are validation errors for every kind of step.
- `queues` (opt, default empty) - list of execution queue names (see Execution queues), e.g.
  `["tests", "{{ worktree_name }}-code"]`. Each entry is a `minijinja` template. A `queues` value
  that is not an array, an entry that is not a string, an entry that is blank (empty or whitespace
  only), or an entry with invalid template syntax is a validation error naming the step, reported
  together with the other workflow violations. Queues cannot be set from task properties or
  `[properties]`. A grouping step may list queues under the same rules; they are ignored.
- `before` (opt, default empty) - list of step names run right before the step as hooks (see Step
  hooks and conditions). They prepare everything the step needs and may set task properties for
  `when`.
- `when` (opt, default empty) - list of `minijinja` expressions over the task properties, checked
  after the `before` hooks. All of them must be true for the step to run; if any is false, the step
  is skipped and counted as passed.
- `after` (opt, default empty) - list of step names run right after the step as hooks, only when it
  ran and succeeded. They log and verify the step's work.
- `output_properties` (opt, default empty) - list of the properties the step returns (see Step
  output). An entry is a property name (string) or a table with `name` (required, string), `type`
  (opt, `string` by default, one of `string`, `boolean`, `number`) and `description` (opt, string,
  passed to Claude or Codex in the output schema; it has no effect on a `cmd` step). A dot in a name
  separates nested object keys, as in `tasks set-property`.
- `claude` (opt) - the `[steps.claude]` block.
- `codex` (opt) - the `[steps.codex]` block.
- `cmd` (opt) - the `[steps.cmd]` block.

A step with more than one of `[steps.claude]`, `[steps.codex]` and `[steps.cmd]` is a validation
error naming the step, reported together with the other workflow violations. `queues`, `before`,
`after`, `when`, `dependencies` and `output_properties` apply to a `codex` step exactly as to a
`claude` step.

Hooks and conditions are validated for every kind of step and reported together with the other
workflow violations:

- Each `before` and `after` entry must name an existing step. A value that is not an array, an entry
  that is not a string, or an unknown step name is a validation error naming the step.
- A step must not reach itself through hook references (e.g. `a.before = ["a"]`, or
  `a.after = ["b"]` and `b.before = ["a"]`). Such a hook cycle is a validation error naming the
  steps. Dependencies do not count for hook cycles.
- A step may be listed more than once in `before` or `after`; each entry runs.
- Each `when` entry must be a non-blank string with valid `minijinja` expression syntax. A value
  that is not an array, an entry that is not a string, a blank entry (empty or whitespace only), or
  an entry with invalid syntax is a validation error naming the step.
- Hooks and conditions cannot be set from task properties or `[properties]`.

`output_properties` is validated for every kind of step, a grouping step included, and each of
these is a validation error naming the step and the entry position, reported together with the
other workflow violations:

- a value that is not an array, or an entry that is neither a string nor a table;
- a name that `tasks set-property` rejects as a key: a name with an empty part (`.a`, `a.`, `a..b`,
  or an empty name), with `garage` as its first part (`garage`, `garage.key`), or with `git` as its
  first part other than `git.target_worktree` (`git`, `git.branch`), with `claude` or `codex` as its
  first part other than `<executor>.model` and `<executor>.effort` (`claude`, `codex.sandbox`), or
  with `model` or `effort` as its first part;
- `git.target_worktree`, `claude.model`, `claude.effort`, `codex.model` or `codex.effort` with a
  `type` other than `string`;
- an entry table without `name`, a `name`, `type` or `description` that is not a string, a `type`
  other than `string`, `boolean` and `number`, or any other key in the table;
- a name declared twice;
- two names where one is the path of the other (`review` and `review.has_issues`), since the output
  object cannot hold both a value and nested keys under `review`.

Output properties cannot be set from task properties or `[properties]`.

`[steps.claude]` keys (any other key is rejected):

- `prompt` (required) - `minijinja` template. A blank prompt or invalid template syntax is a
  validation error naming the step.
- `model` (opt, default `claude.model` in `[properties]`, else `claude-opus-5-5`) - any non-blank
  string. Garage keeps no list of known models, so new models can be used as soon as Claude Code
  supports them. A blank or non-string model is a validation error.
- `effort` (opt, default `claude.effort` in `[properties]`, else `xhigh`) - any non-blank string,
  passed to Claude Code as written, e.g. `max` or `turbo`. Garage keeps no list of known efforts. A
  blank (empty or whitespace only) or non-string effort is a validation error naming the step,
  reported together with the other workflow violations.
- `permission_mode` (opt, default `auto`) - the Claude Code permission mode of the step, passed as
  `--permission-mode` exactly as written, e.g. `acceptEdits`, `plan` or `bypassPermissions`. Any
  non-blank string is accepted: Garage keeps no list of known modes, so new modes can be used as
  soon as Claude Code supports them. A blank (empty or whitespace only) or non-string
  `permission_mode` is a validation error naming the step, reported together with the other workflow
  violations. It cannot be set from task properties or `[properties]`, and is an unknown key at the
  step level, in `[steps.codex]` and in `[steps.cmd]`.

`[steps.codex]` keys (any other key is rejected):

- `prompt` (required) - `minijinja` template. A missing, non-string or blank prompt, or invalid
  template syntax, is a validation error naming the step.
- `model` (opt, default `codex.model` in `[properties]`, else none) - any non-blank string, passed
  to Codex with `--model` exactly as written. Without a model Garage passes none and Codex uses its
  own configuration.
- `effort` (opt, default `codex.effort` in `[properties]`, else none) - any non-blank string, e.g.
  `minimal`, passed to Codex as `model_reasoning_effort` exactly as written. Without an effort
  Garage passes none.
- `sandbox` (opt, default `workspace-write`) - the Codex sandbox mode, passed as `--sandbox` exactly
  as written. Known Codex values are `read-only`, `workspace-write` and `danger-full-access`, but
  any non-blank string is accepted: Garage keeps no list of them. It cannot be set from task
  properties or `[properties]`, and is an unknown key at the step level, in `[steps.claude]` and in
  `[steps.cmd]`.

A blank or non-string `model`, `effort` or `sandbox` is a validation error naming the step, and all
violations of a `[steps.codex]` block are reported together with the other workflow violations.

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
claude.model = "claude-opus-5-5"
claude.effort = "high"
codex.model = "gpt-5.5"
codex.effort = "high"
git_base_branch = "origin/main"
```

- `claude` and `codex` are the workflow-wide default model and effort of the `claude` and `codex`
  steps, used for steps that set neither themselves when the task has no override (see Task
  overrides). Each is a table, written as `claude.model = "..."` or as a `[properties.claude]`
  table, with the optional keys `model` and `effort`, each any non-blank string passed to the CLI
  exactly as written. `claude = {}` sets nothing, so `claude` steps use the built-in defaults. A
  `claude` step reads only `claude` and a `codex` step only `codex`; neither applies to `cmd` and
  grouping steps. They are not template variables and are never merged into the task properties.
- The flat `model` and `effort` keys are no longer supported: they are validation errors pointing to
  `claude.model` and `claude.effort`, and they never become ordinary default properties.
- Every other key is a default task property, used when the task properties do not have the key,
  e.g. as a template variable or as `git.target_worktree` (see Target worktree). A `permission_mode`
  or `sandbox` key is such an ordinary property: it does not change the permission mode or the
  sandbox of any step.
- `git = { target_worktree = "..." }` sets the default directory of all tasks. A task that does not
  have `git.target_worktree`, including a task with `{"git": {}}`, gets it; a relative default is
  resolved against the task's project directory each time a step or hook starts.
- The task's own properties win. Objects are merged recursively: when both the default and the task
  have an object under the same key, the task gets the keys of both, and on a conflict at any level
  the task value wins. When either value is not an object, the task value replaces the default
  entirely. A task without properties, or with properties that are not an object, gets all
  defaults.
- Any TOML value with a JSON equivalent is accepted: strings, integers, floats, booleans, arrays and
  tables (nested tables become nested objects).
- Defaults are applied when a step runs and are never written to the stored task.

`[properties]` is no less strict than task properties. Each of these is a validation error naming
the offending key (e.g. `properties.claude.model`), reported together with the other workflow
violations:

- a top-level `model` or `effort` (`properties.model: no longer supported, use 'claude.model'`);
- a `claude` or `codex` value that is not a table (`properties.claude`), a key under it other than
  `model` and `effort` (`properties.codex.sandbox`), or a `model` or `effort` under it that is not a
  string or is blank (`properties.claude.model`, `properties.codex.effort`);
- a top-level `garage` key (reserved for Garage);
- a top-level key equal to a step name (per-step settings belong in the step itself);
- a `git` value that is not a table (`properties.git`), a key under `git` other than
  `target_worktree` (`properties.git.<key>`), or a `target_worktree` that is not a non-blank string
  without a NUL character (`properties.git.target_worktree`);
- a TOML date/time value or a non-finite float (`nan`, `inf`) at any level, which have no JSON
  equivalent.

##### Template for prompts

Use `minijinja` library.

- Each top-level key of the task properties is a template variable, e.g.
  `{{ git.target_worktree }}`, except the reserved `garage` key. Executor settings are not template
  variables: the top-level `claude` and `codex` keys, and `<step>.claude` and `<step>.codex` inside
  a `<step>` object, are left out (see Task overrides), as are flat `model` and `effort` keys stored
  before the executor settings.
- The workflow default properties are template variables like task properties (see Default
  properties): a prompt using `{{ git_base_branch }}` renders for a task that does not set it when
  `[properties]` sets it. The `claude` and `codex` defaults are not template variables, so
  `{{ codex.model }}` is a missing variable.
- The reserved `garage` object is always available and always comes from Garage: `garage.task_id`
  is the ID of the task being run and `garage.project_id` is the ID of its project. A stored
  `garage` property is ignored, and `[properties]` cannot set it.
- A missing variable makes the task `DRAFT`.
- The prompt of a `[steps.codex]` block, step `queues` entries and the `cmd` of a `[steps.cmd]`
  block are rendered with the same variables as a `[steps.claude]` prompt. A missing variable in
  them makes the task `DRAFT` too.
- Step `when` expressions are evaluated with the same variables as the step prompt (see Step hooks
  and conditions).
- A missing variable in a hook's prompt, command or queue names makes the task `CANCELLED` (see
  Hook outcomes).

#### Garage storage

Stores projects and tasks using sqlite database. Provides API for other crates. Every write of task
properties (`tasks add`, `tasks update`, `tasks set-property` and the saved output properties of a
step) checks the `claude` and `codex` properties and rejects the flat `model` and `effort` keys (see
Task properties), checks the `git` property and resolves `git.target_worktree` against the directory
of the task's project, read in the same transaction as the write (see Target worktree).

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
      time for new tasks).
- index on tasks.project_id

A new database file is created when it is missing. A single migration creates both tables and the
index and records schema version 4 in one transaction. It runs only when the database has no schema
yet; opening a database at version 4 changes neither its schema nor its rows.

## Tech stack

- Use `clap` library as a command line argument parser.
- Use `sqlite` database and `sqlx` library to access the database.
- Use `minijinja` library for templates.
- Use `tracing` and `tracing-subscriber` for logging: they create, timestamp, format and print every
  log line. A per-layer filter keeps the `claude tool` and `codex tool` lines out of the terminal,
  and a custom layer routes the lines of each task, found by its `task_id`, to its log files.
- Use `flexi_logger` (0.32) only to write and rotate the task log files (`FileLogWriter` with
  `Criterion::Size`, `Naming::NumbersDirect`, `Cleanup::Never` and `append`). It requires Rust 1.91,
  the minimum `rust-version` of the workspace.
- Use `rustix` for Unix system calls.
