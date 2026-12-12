---
name: prd
description: Create a comprehensive, production-grade Product Requirements Document (PRD) that bridges business vision and technical execution. Use when the user wants to write, draft, or design a PRD for a feature or product.
license: MIT
metadata:
  version: "1.0"
---

Create a Product Requirements Document (PRD) - a concise blueprint that aligns engineers,
designers, and stakeholders on **what** a feature does and **why** it is being built, without
dictating the engineering **how**.

A good PRD is a source of truth: every section is short, brief, and human-understandable. Cut
anything that does not help a reader decide scope, validate completeness, or understand the value.

---

**Input**: The user's request should name the feature or product to document. If it is unclear,
ask before proceeding.

## Steps

1. **Identify the target feature**

   If the user has not clearly stated what the PRD is for, use the **AskUserQuestion tool**
   (open-ended) to ask what feature or product they want to document.

   **IMPORTANT**: Do NOT proceed without knowing the target feature.

2. **Gather context about the feature**

   Before writing, obtain a small, focused amount of context so the PRD is grounded in reality —
   not generic boilerplate. For example, if the feature is about workforce requests, find out what a
   workforce request is and which existing capabilities the new feature touches.

   Two sources, two rules:

    - **Codebase / investigation — product details only.** When you search the codebase to
      understand the feature, extract only the **product** description and product-level details:
      what the capability is, who uses it, what it does, and how it behaves from a user's point of
      view. **Omit technical details** found during investigation — implementation, class names,
      schemas, SQL, infrastructure. They do not belong in the PRD's understanding of the product.
    - **Source proposal — preserve everything, technical details included.** If the user provided a
      source proposal or brief, read it in full and capture **every** detail it contains —
      including technical details, constraints, numbers, and edge cases. The PRD must not drop any
      information from the source; place technical details in the section where they belong (e.g.
      Functional Requirements, Acceptance Criteria, or a `## Technical Notes` section).

   Use `Grep`/`Explore` to read the most relevant files for product understanding. Keep this
   lightweight: you need enough to describe the product accurately, not an audit.

3. **Resolve unknowns before writing acceptance criteria**

   Acceptance criteria must be concrete and testable. If you lack the information to make them
   specific and unambiguous, use the **AskUserQuestion tool** to clarify (e.g. expected behavior,
   edge cases, success thresholds, what is explicitly out of scope). Prefer asking over guessing
   when a wrong assumption would change scope or validation.

4. **Write the PRD**

   Create the document in the `prd/` folder at the repository root:
   `prd/<feature_name>.md` (kebab/snake-case the feature name). Create the `prd/` folder if it
   does not exist. Fill every section briefly — omit a section only if it genuinely does not apply,
   and say so rather than padding it.

5. **Confirm**

   After writing, summarize in 2-3 lines: the feature, where the file lives, and any open questions
   that still need a stakeholder's answer.

## PRD Template

```markdown
# PRD: <Feature Name>

## Overview & Goals

<1-3 sentences: the high-level vision and what success looks like. State the goal and the
measurable outcome if one exists.>

## Problem Statement

<The customer / user pain point this feature addresses. Why does it matter now?>

## Context

<A brief, grounded explanation of the surrounding system the feature touches — the relevant domain
concept and existing capability (e.g. "Workforce requests are ... ; today they ..."). Keep it to
what a reader needs to understand the feature.>

## Target Feature

<A short, plain-language description of what is being built.>

## Scope

**In scope**

- <What this feature will do.>

**Out of scope**

- <What this feature explicitly will NOT do, to prevent scope creep.>

## Functional Requirements

<A detailed, bulleted list of what the system must do. Be specific and unambiguous — each item
should be independently verifiable.>

- The system must ...
- The system must ...

## Acceptance Criteria

<For each major requirement or user story, give testable criteria. Use Given/When/Then or a
checklist. These validate that the feature is complete and correct.>

### <Requirement / user story>

- **Given** <context> **When** <action> **Then** <expected result>
- ...

## Technical Notes

<Technical details, constraints, or implementation considerations carried over from the source
proposal that do not fit cleanly above. Include them verbatim in meaning — do not drop them.
Omit this section only if there are none.>
```

## Guidelines

- **Keep it brief — but never at the cost of information.** Cut filler, restating the obvious, and
  padding. Do NOT cut substance: brevity means saying each thing once and clearly, not omitting
  details that exist in the source.
- **Preserve everything from the source proposal.** If a source proposal or brief was provided, the
  PRD must retain all of its information, including technical details. Reword for clarity and move
  details into the right section, but never silently drop a requirement, constraint, number, or
  edge case. Technical material that has no natural home goes in `## Technical Notes`.
- **Investigation is for product understanding, not technical detail.** Technical details you
  discover while exploring the codebase stay out of the PRD. The only technical details that belong
  in the PRD are the ones carried over from the source proposal.
- **Be specific in requirements and acceptance criteria.** Vague requirements ("should be fast")
  are bugs — quantify or describe them so they can be validated.
- **Ground the Context section in the real system** using the product-level understanding from
  step 2 — describe the capability, not its implementation.
- **Define both sides of scope.** What is out of scope is as important as what is in.
- **Ask, don't guess**, when missing information would make acceptance criteria wrong or ambiguous.

## Guardrails

- Do NOT write code or implement the feature — a PRD describes the **what** and **why**, not the
  **how**.
- Do NOT lose any information from the source proposal — technical details included. When in doubt,
  keep it (in `## Technical Notes` if nowhere else fits).
- Do NOT invent context. If you could not find or confirm something, mark it as an open question.
- Do NOT pad sections to look complete. A short, accurate PRD beats a long, vague one.
- Verify the file exists after writing before reporting completion.
- The file name of the PRD should match the name of the given proposal.
