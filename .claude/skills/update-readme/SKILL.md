---
name: update-readme
description: Update README.md for a new or changed feature, keeping it brief and in its current structure. Use when the user asks to update, refine or document something in the README.
argument-hint: [prd path or feature]
---

Update `README.md` for `$ARGUMENTS`. Without arguments, find what changed in the uncommitted
changes (`git status`, `git diff`, `PROJECT_SPEC.md`) and what the README does not cover yet.

The README is a short guide for humans, not a specification. It covers the main features and how
to use them. Every rule, edge case and detail stays in `PROJECT_SPEC.md`.

Keep the structure:

- Change only the sections the feature touches. Do not reorder, rename, merge or rewrite the
  others, and leave `Rationale` and `Contribution` as they are.
- Each section is a brief description, then a structured view of how to use it: a command or TOML
  example, then a short list of keys or options.
- Cover a new feature inside the section it belongs to: extend its example and its list. Add a new
  section only for a feature used on its own, such as a new subcommand.

Keep it brief:

- One line per key or option, saying what it is for, not how it behaves in every case.
- Do not write which status a task moves to (`CANCELLED`, `DRAFT`), retries and postponement, log
  lines, validation errors, crash handling or other edge cases.
- Prefer extending the existing example over adding a new one. Keep examples short, realistic and
  valid for the current code: every referenced step exists, and every template and condition works
  with strict undefined variables.
- Fix or remove statements the change made untrue.

Wrap lines at 100 characters like the rest of the file. Check that `git diff README.md` is a small,
focused change. Do not commit. Finish with a short summary of the sections you changed.
