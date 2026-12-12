---
name: research-to-proposal
description: Distill research into a brief proposal (Problem, Solution, Requirements). Use when the findings already exist, in a file, in the discussion so far or in any other source, and the user wants a proposal formed from them.
argument-hint: "[file, folder or link; default: this discussion] [problem to distill]"
---

# Research to proposal

Distill research into a proposal. Research is whatever holds the findings: a file or a folder, the discussion in this
conversation, or any other source the user points at, such as a thread, a ticket or pasted notes. The research keeps
the evidence, the options and the detail. The proposal keeps one problem, its solution, and the guardrails any solution
must keep. The exact solution can be researched later from the proposal, so a clear problem with an open solution is a
complete proposal.

## Steps

1. **Take in the research in full.** With no source named, it is the discussion so far; fetch a source that is not yet
   in the conversation. Done when you can state every problem it holds in one sentence each.
2. **Pick one problem.** A proposal carries one problem: findings that share one cause and one fix are one problem.
   When the research holds several and the user named none, ask which one to distill; every other problem gets its own
   proposal.
3. **Write the proposal** from the template to `proposals/NNN_<title_in_snake_case>.md`. `NNN` is the next free number
   in `proposals/`.
4. **Cut.** Rewrite until the file keeps every limit of the template and every rule below.
5. **Report** the file path and, in a line or two, what the research leaves open: an undecided solution, a guardrail
   you suspect but could not confirm.

## Template

```markdown
# <The change, in a few words>

_Jira: <ticket>_

## Problem

<1-3 sentences: what is wrong or missing today, and who it affects.>

## Solution

<1-5 sentences: how the proposal solves the problem.>

- **<Feature>**: <1-2 sentences: what it does.>

## Requirements

- <A guardrail: one statement that must hold in the finished work.>
```

## Rules

- **Source.** Every statement comes from the research or from the user. In a discussion, the latest word on a point is
  the one that counts.
- **Independence.** The proposal stands alone: a reader who never saw the research understands all of it. Its text
  states each fact in its own words and never names, links or cites the research ("finding 3", "as discussed").
- **Brevity.** A sentence stays only when the reader needs it to start the work. Evidence, measurements, timelines and
  rejected options stay in the research.
- **Header line.** `_Jira:_` stays when the ticket of this work is known.
- **Problem.** A proposal about a product feature states the problem in product terms: what a user or the business
  cannot do, or gets wrong. Technical terms enter only when the problem itself is technical (a deadlock, a slow query).
- **Solution.** The solution the research recommends; its alternatives stay in the research. Top-level technical
  details appear only when the research or the user states them explicitly. When the research recommends none, write
  the outcome a solution must reach and say that the design is open. When the solution consists of several features,
  the opening sentences say how they solve the problem together and the list names every feature; a solution of one
  feature has no list.
- **Requirements.** Each bullet is a guardrail, product or technical: one statement that must hold in whatever solution
  gets built, and that can be checked in the finished work. The kinds: the expected behavior in a particular case; a
  field the web form must have; a technical constraint such as "reevaluation is batched". A guardrail adds a constraint
  that the Problem and the Solution do not already state, so one bullet can be enough. The steps of building the
  solution belong to the later design.

## Example

An invented proposal, for the level of detail only:

```markdown
# Decline reason for an invitation

## Problem

Experts decline invitations to workforce requests without saying why. A manager cannot tell a weak offer from a wrong
audience.

## Solution

Collect the reason at the moment of decline and give it to the manager of the workforce request.

- **Decline reason**: on decline the Expert picks a reason from a fixed list or writes their own.
- **Reasons summary**: the manager sees how often each reason was given on their workforce request.

## Requirements

- The decline form has a required `reason` field: a fixed list of options plus free text.
- An expired invitation is not a decline and has no reason.
- Reasons are shown per workforce request in aggregate, never per Expert.
```

The research behind it also held decline counts by month, three form layouts and a table design. The proposal has none
of them and does not mention the research.
