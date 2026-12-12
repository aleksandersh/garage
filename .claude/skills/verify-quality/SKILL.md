---
name: verify-quality
description: Verify and fix the quality of the uncommitted changes that implement a PRD. Use when the user asks to verify, review or check the quality of a PRD implementation, given the path to the PRD file.
argument-hint: <prd path>
---

Verify the quality of the uncommitted changes (`git status`, `git diff` and new untracked files)
that implement the PRD `$ARGUMENTS`, and fix every problem you find:

- Every requirement and acceptance criterion of the PRD is implemented and covered by tests.
- The project specification describes the implemented behaviour.
- The code follows `AGENTS.md` and reads like the surrounding code: naming, idioms, structure, no
  duplication and no dead code.
- No correctness bugs, unhandled edge cases or leftover debugging code.
- `cargo fmt --all` leaves no changes, `cargo clippy --workspace --all-targets -- -D warnings`
  passes and `cargo test --workspace` passes.

Validate the changes according to Rust best practices and code conventions. Find any bad code
patterns, code style issues, probable bugs, architecture issues, security issues and other problems.

Consider Rust best practices and consult with https://google.github.io/styleguide/rustguide.html .

Do not commit. Finish with a short summary of what you checked and fixed.
