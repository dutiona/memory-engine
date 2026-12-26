# Project Management

This repository is managed with a reproducible, label-routed **GitHub Projects-v2** system. Issues and PRs are classified by a canonical label taxonomy, and tracked on three project boards. The tooling lives under `utils/scripts/github-pm/` as a desired-state reconciler: target facts are version-controlled manifests; idempotent module scripts converge GitHub to them (`query → diff → apply`), and `03-verify.sh` is the fail-loud acceptance gate.

The agent-facing labelling contract (what every issue MUST carry) is duplicated byte-identically into `CLAUDE.md`, `AGENTS.md`, and `GEMINI.md` under the `<!-- pm-contract:* -->` markers. This page is the operator's reference: the full taxonomy, the project/field schema, and the one-time UI steps that the GraphQL API cannot perform.

Plan tracking issue: **#239**.

## Label taxonomy

The label set is split so other repos (`reify`, `coraly`) can adopt the suite by swapping a single per-repo file:

- **Core (cross-repo), 25 labels** — `utils/scripts/github-pm/manifests/labels.core.json`: `type:*` (11), `severity:*` (5), `status:*` (3), `priority:*` (2 convenience), `super-qa*` (4).
- **Area (per-repo), 14 labels** — `utils/scripts/github-pm/manifests/labels.area.memory-engine.json`: `area:*`.

### Hard rule

Every issue carries **exactly one** `type:*` and **exactly one** `area:*` (epics may omit `area:*`). `type:*` labels are mutually exclusive; `severity:*`, `status:*`, `priority:*`, and `super-qa*` are additive. See the `## Issue Labeling Convention` block in `CLAUDE.md` / `AGENTS.md` / `GEMINI.md` for the per-label meanings and the `addSubIssue` epic-linking snippet.

### `type:*` (11, mutually exclusive)

`type:bug`, `type:feature`, `type:enhancement`, `type:refactor`, `type:test`, `type:chore`, `type:docs`, `type:plan`, `type:epic`, `type:research`, `type:security`.

### `area:*` (14, pick one; epics may omit)

`area:core`, `area:storage`, `area:retrieval`, `area:consolidation`, `area:forgetting`, `area:temporal`, `area:cognitive`, `area:knowledge`, `area:cli`, `area:mcp`, `area:docs`, `area:build`, `area:qa`, `area:viz`.

### Additive

- `severity:*` — `critical`, `high`, `medium`, `low`, `info`.
- `status:*` — `blocked`, `parked`, `needs-design`.
- `priority:*` — `critical`, `high` (convenience mirrors of P0/P1; the full P0–P4 scale lives in the `Priority` project field).
- `super-qa*` — `super-qa`, `super-qa:auto-fix`, `super-qa:debated`, `super-qa:security-fallback`.

> **Label renames are association-stable.** Migrations use `gh label edit --name` (node-id-stable), never delete+recreate. Renames propagate to **closed** issues, so historical queries (e.g. `--state closed --label type:enhancement`) keep working.

## Projects-v2 fields

Three custom single-select fields are defined on each project via GraphQL (`updateProjectV2Field` accepts `singleSelectOptions`, so options are API-settable, including the built-in `Status`):

| Field        | Options                                                                                |
| ------------ | -------------------------------------------------------------------------------------- |
| **Status**   | `Todo`, `In Progress`, `In Review`, `Done`                                             |
| **Priority** | `P0 Critical`, `P1 High`, `P2 Medium`, `P3 Low`, `P4 Deferred`                         |
| **Phase**    | `Phase 4`, `Phase 5a`, `Phase 5b`, `Phase 5 (indep)`, `Phase 6`, `Phase 7`, `Deferred` |

## The three projects + routing

| Project                   | URL                        | Items                                                     |
| ------------------------- | -------------------------- | --------------------------------------------------------- |
| **Memory Engine — Main**  | `users/dutiona/projects/4` | Every issue and PR.                                       |
| **Bug & Security Triage** | `users/dutiona/projects/5` | Issues labeled `type:bug` **or** `type:security` (also).  |
| **Roadmap**               | `users/dutiona/projects/6` | Curated — maintainers add items manually; not automatic.  |

The boards fill themselves: each project's own auto-add workflow, in its **Workflows** settings, adds the items above. No job of this repository does. A GitHub Action used to (`add-to-project.yml`); it was removed with its renderer on 2026-12-26, because its token was refused on every run and the boards no longer needed it (#988). Triage is chosen by label, so a correct `type:*` is what places an issue there.

The reconciler scripts run **locally** with the operator's **CLI token**, a classic PAT with `repo` + `project` scope. It is never stored in the repository.

## One-time UI checklist (NOT API-writable)

The Projects-v2 GraphQL schema has **no** `createProjectV2View` / `updateProjectV2View` mutations, and `ProjectV2View.filter` / `groupByFields` / `sortByFields` are read-only. Views and the built-in close→Done automation must be configured once in the web UI. (Field options, including `Status`, are scripted — do **not** redo them here.)

### Per project: built-in automations

In each project's **Workflows** settings, enable:

- **Auto-add to project**, with the filter of the table above (Main and Triage)
- **Item added → set `Status` = `Todo`**
- **Issue/PR closed → set `Status` = `Done`**

> **Projects-v2 view model:** you **group** by a _field_ (`Status`/`Priority`/`Phase`/`Parent issue`) and **filter** by labels or fields. Labels can't be a grouping axis (so per-`area:*` views are _filtered_ tables, not grouped), there is **no label wildcard**, and "critical path" isn't a label (the `Priority` field is its proxy).

### Memory Engine — Main (#4) views

| View                  | Layout | Group by         | Filter                                 |
| --------------------- | ------ | ---------------- | -------------------------------------- |
| **Daily Kanban**      | Board  | `Status`         | `-status:Done`                         |
| **Roadmap by Phase**  | Board  | `Phase`          | `is:open`                              |
| **Priority triage**   | Table  | `Priority`       | `is:open`                              |
| **Epics**             | Table  | `Parent issue` † | `label:"type:epic"`                    |
| **Super QA**          | Table  | `Status`         | `label:"super-qa"`                     |
| **Orphans** (hygiene) | Table  | —                | `no:label` ‡                           |
| **Area tables ×14**   | Table  | `Status`         | `label:"area:<x>"` — one view per area |

Area filters (one Table each): `area:core` · `area:storage` · `area:retrieval` · `area:consolidation` · `area:forgetting` · `area:temporal` · `area:cognitive` · `area:knowledge` · `area:cli` · `area:mcp` · `area:docs` · `area:build` · `area:qa` · `area:viz`.

### Bug & Security Triage (#5) views

| View                         | Layout | Group by   | Filter                                      |
| ---------------------------- | ------ | ---------- | ------------------------------------------- |
| **Bug & Security**           | Board  | `Status`   | `is:open`                                   |
| **Bugs**                     | Table  | `Priority` | `label:"type:bug"`                          |
| **Security**                 | Table  | `Priority` | `label:"type:security"`                     |
| **Hot**                      | Table  | `Priority` | `label:"severity:critical","severity:high"` |
| **Needs priority** (hygiene) | Table  | —          | `no:priority`                               |

### Roadmap (#6) views

| View              | Layout | Group by         | Filter                                                         |
| ----------------- | ------ | ---------------- | -------------------------------------------------------------- |
| **Roadmap**       | Board  | `Phase`          | `is:open`                                                      |
| **Critical Path** | Table  | `Status`         | `priority:"P0 Critical","P1 High"` _(proxy for the 11 + #221)_ |
| **By Epic**       | Table  | `Parent issue` † | `is:open`                                                      |
| **Blockers**      | Table  | —                | `label:"status:blocked"`                                       |

**†** `Parent issue` grouping clusters items under their epic umbrella (GitHub's sub-issue grouping); if your account doesn't expose it, group by `Phase` and rely on the native sub-issue progress bars.
**‡** No label wildcard exists, so `Orphans` can only catch _zero-label_ items (`no:label`) — an issue with an `area:*` but no `type:*` won't surface. The real type/area enforcement is the agent contract + `03-verify.sh`, not this view.

## Verifying

Re-run any reconciler script: it should converge to zero changes and exit 0. The acceptance gate:

```bash
utils/scripts/github-pm/03-verify.sh --full   # exit 0 == label set matches manifest, every issue has type:*+area:*, no phase-*/deferred
```
