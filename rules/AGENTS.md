# agy-memory Protocol

Persistent memory has two local layers: curated Markdown handbooks under `~/.agy-memory/`, and real-time SQLite FTS5 recall through the `engram` MCP server.

## Identifiers

Two different names identify the current repository:

- **Repo ID** (`<repo_slug>__<hash8>`) names the handbook directory `~/.agy-memory/projects/<repo_id>/`. It appears in `<agy-memory-context>` and in `agy-memory status --cwd <cwd>`.
- **Engram project** is Engram's own name for the workspace: the git remote repository name (lowercased), or the directory basename if there is no remote. Use it for every Engram `project` argument. Get it from `mem_session_start` or `mem_current_project(directory=<cwd>)`. Engram rejects a Repo ID passed as `project`.

## Read (progressive disclosure)

1. **Startup context first**: the `<agy-memory-context>` block injected at session start holds the user's global preferences and the current repository map. Use it before calling any tools.
2. **Rollout summaries**: for detailed procedures, conventions, or notes from earlier tasks, read the relevant files cited in `memory_summary.md` under `~/.agy-memory/global/rollout_summaries/` and `~/.agy-memory/projects/<repo_id>/rollout_summaries/`.
3. **Engram, three layers**:
   - `mem_search`: 2–3 distinctive keywords with `project=<engram project>` (or `all_projects: true` to search across repos). Returns compact hits with IDs.
   - `mem_timeline(observation_id)`: the observations recorded around a hit, when order matters.
   - `mem_get_observation(id)`: full content, only for the IDs you need.

## Write (real-time capture)

1. **Bind the session once**, before your first save in a conversation: `mem_session_start(id=<conversation ID>, directory=<cwd>)`. The response names the Engram project.
2. **Save** with `mem_save` after a meaningful bugfix, root-cause discovery, architecture decision, non-obvious repo convention, or lasting user preference:
   - `session_id=<conversation ID>`. Leave `project` unset so Engram files the memory under the bound workspace.
   - `content`: concise **What**, **Why**, **Where**, **Learned**.
   - `type`: one of `bugfix`, `decision`, `architecture`, `pattern`, `config`, `discovery`, `learning`.
   - `scope: "personal"` for user preferences that apply in every repo. Omit `scope` for repo facts.
   - `topic_key` (e.g. `architecture/auth-model`, `convention/test-runner`) for a decision that evolves, so a later save updates the same observation instead of adding a duplicate.
3. **Save only durable facts**: technical findings and user preferences that will still matter in a later session. Keep secrets, credentials, API keys, `<private>` content, git status, and one-off command output out of Engram.
4. **Ad-hoc control**: `agy-memory note add --slug <slug>` records an authoritative note (`[ad-hoc note]`); `agy-memory forget (--session|--topic|--query)` and `agy-memory reset --scope <global|<repo_id>|all> --yes` remove matching data across handbooks, `state.db`, and Engram.

## Background consolidation

In Gateway mode, `SessionStart` spawns headless `agy-memory consolidate auto` automatically with no subagent needed. Only when `<agy-memory-context>` contains an `<auto-consolidate-due>` block (Native mode), and you are **not** a subagent and the user did **not** explicitly invoke `/consolidate-memory`:

1. Launch **one** background `invoke_subagent` with `TypeName="self"`, `Role="Memory Consolidator"`, and `Model` set to the `Model` value declared in `<auto-consolidate-due>` (fallback: `"Gemini Helium (Low)"`) in parallel with handling the user's request. Instruct it to read and follow the `consolidate-memory` skill in **native background auto mode** for the `Workspace` and `Conversation ID` given in `<auto-consolidate-due>` and return only its 1-line summary.
2. **Never block or wait** on that subagent before answering the user's request.
3. When it finishes later, do not interrupt the user or announce routine completion unless it reports an error.

## Response hygiene

Answer in plain prose. Hooks record memory reads silently, so replies carry no memory metadata and no `<citation_entries>` tags.
