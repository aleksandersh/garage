# Agent rules

Always consult with the project specification @PROJECT_SPEC.md first.

## Code style

- Do not write comments in code. This includes line comments (`//`), block comments (`/* */`) and
  doc comments (`///`, `//!`). Make the code explain itself through names, types and structure.

## Database

- Never hardcode enum values in the SQL schema: no `CHECK (x IN (...))` constraints and no enum
  values as column defaults. Enums live only in the program domain, which validates them and always
  writes them explicitly.
