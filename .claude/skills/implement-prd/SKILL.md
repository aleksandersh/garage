---
name: implement-prd
description: Implement a PRD with spec updates and tests, without committing. Use when the user asks to implement a PRD, given the path to the PRD file.
argument-hint: <prd path>
---

Implement the PRD `$ARGUMENTS`. Read it in full.

Follow `AGENTS.md`. Update the project specification (`PROJECT_SPEC.md`) so it describes the
feature as the PRD requires, keeping its style and level of detail. Implement the code, update
existing tests and add tests for every acceptance criterion of the PRD. Make sure `cargo build`
and `cargo test` pass. Do not commit.
