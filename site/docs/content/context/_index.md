+++
title = "Context"
weight = 31
[extra]
group = "Concepts"
+++

# Context

Everything the model knows about your project passes through one context window, and every token in it costs money and attention. This page covers what Maki puts there, when, and where you should put things so they land well.

## What loads when

```
session start (paid every request)   on demand (paid when used)
──────────────────────────────────   ─────────────────────────────────
system prompt                        file contents   read / index / grep
tool definitions                     skill bodies    skill tool
instruction files (AGENTS.md, ...)   memory notes    memory tool
memory tag names                     subdir rules    first read there
skill names + descriptions           MCP tool defs   tool_search
```

The left column is the fixed overhead of every single request, so Maki keeps it small on purpose: a skill contributes one description line, memories one list of tags, a big MCP server one search tool. The bodies stay on disk until the agent asks.

## One prompt per session

Maki keeps the system prompt and initial tool definitions stable across requests. Providers cache by prefix, so an edit near the front makes the next request pay for the whole conversation again. On Claude models it also drops earlier thinking.

`tool_search` lists specialized built-ins such as `browser`, `review_diff` and `task_board` alongside [deferred MCP tools](/docs/mcp/#tool-search). With native deferral the provider loads matches by reference. Otherwise Maki appends matching definitions on the next request. A search inside `code_execution` returns matches to the script without changing the next request. Set `agent.defer_builtin_tools = false` to send all enabled built-ins up front.

When something changes mid-session (the date, the model, plan mode, the directory after `/cd`, a new memory tag), Maki appends a short update before your next message.

A fresh prompt is built only on compaction, or for a change an update cannot carry: different tools (`/reload`, `/workflow`, a model with other capabilities) or a resume with different [`--system-prompt` or `--append-system-prompt`](/docs/cli/#shared-flags-detail) text. Such a change starts the cache over, and Maki tells you when it happens.

Claude binds each thinking block to the prompt it was written under. Accounts that enforce this reject a request whose prompt moved under earlier thinking. When that happens Maki drops all earlier thinking once, tells you, and the session goes on. Later thinking is bound to the new prompt.

A resumed session keeps its prompt across Maki upgrades, as long as the upgrade left the tools alone. Run `/compact` to pick up the new default.

A request carries at most 100 images. Past that, Maki replaces the oldest 25 with a note at once, so the cache breaks once per 25 images rather than on every one.

## Parallel task handoffs

`/orchestrate <objective>` assigns a fresh `.maki/orchestrate/<run>/` path.
Follow-up messages reuse that path. A bare `/orchestrate` toggles the mode.
Outside this mode, the manager uses a ledger for multi-worker implementation
but can skip it for small tasks and independent research.

- The manager owns `plan.md`: task IDs, dependencies, file ownership, acceptance
  criteria, status, and one verification owner per worktree.
- The manager owns `notes.md` for shared decisions and findings.
- Each worker owns `tasks/<id>.md`, containing its brief and compact handoff.
  Read-only workers return their handoff for the manager to record.

Pass the task record path as `task.ledger`. Include ownership, resolved inputs,
prior findings and acceptance checks in the brief. Workers consult the shared
files when referenced or needed.

Batch ready tasks together. When one result unlocks more work, set
`background = true` on the batch children and `wake_on_finish = true` on that
prerequisite. The manager can dispatch the next task while siblings still run.
Use a blocking batch when you need every result before continuing.

Workers sharing a worktree leave builds, tests, and formatters to the assigned
verification owner after edits settle. These are agent instructions, not a
runtime scheduler or filesystem lock.

For dependent edits the manager can use `task_board` to keep `board.json` next to the ledger. Each change names the current revision. A worker can claim a task once its dependencies finish. A task needs a passing result for each declared check before completion. The manager supplies the command again at verification and Maki checks that it matches the declaration. Scope overlaps produce warnings. They do not prevent writes or start workers.

Set `retain = true` on `task` to keep a successful worker for an explicit follow-up with `resume` and a new `prompt`. Only the main agent in that chat can reuse it. Retention requires an unchanged Git workspace and cannot be combined with `output_schema`. Maki checks the index, tracked files and non-ignored untracked files. Start a fresh task if the check fails. Each session keeps up to eight workers in a 4 MiB file.

## Bounded goals

Start a goal in an idle chat with an empty queue:

```text
/goal --turns 12 --rounds 2 --usd 3 Fix the failing parser tests
```

`--turns` limits model turns (default 12, maximum 100). `--rounds` limits automatic continuations (default and maximum 3). `--usd` is optional. The request that crosses the budget can finish. An unpriced model cannot enforce a dollar limit.

Use `/goal status`, `/goal pause` or `/goal cancel`. Pausing stops automatic continuations, not the current request. To require a check, pause the goal, run `/goal verify bash cargo test -p parser` or use `pwsh` instead of `bash`, then `/goal resume`. Send a message to continue. The model calls `goal_finish` alone after its last changes. The check runs through normal tool permissions. Without a check the model reports completion itself.

## Command result captures

When `bash` or `pwsh` shortens output, including through the tool's `tail`
parameter, it reports a `Full output` path and explicit exit status. Interrupted
commands retain nonempty partial output too. Read the capture instead of
repeating a build or test for its diagnostics. Use runner loggers or result
artifacts for details the runner does not print.

Captures are private, uniquely named OS-temp logs. They survive session shutdown
until the OS or user removes them. Complete successful output needs no capture
and stays unchanged for programmatic consumers.

## Plugin prompt overrides

Plugins can replace a named prompt section or a complete template with
[`maki.api.set_prompt`](/docs/lua-api/#maki-api-set_prompt). Maki keeps its
coding defaults when no plugin replaces them.

```lua
maki.api.set_prompt({
    prompt = "system",
    slot = "conventions",
    content = "State uncertainty and cite the evidence you used.",
})

maki.api.set_prompt({
    prompt = "system",
    content = "You help analyse information.\n{{tool_usage}}\n{{instructions}}",
})
```

The first call replaces the default conventions and keeps other sections. The
second supplies the whole template. Sections, tool hints, and project
instructions appear only at explicit markers. No environment or coding
instructions are appended to a complete replacement.

| Prompt ID | Consumer |
| --- | --- |
| `system` | Main agent in the TUI, print, SDK, and ACP |
| `research`, `general` | Built-in task agents |
| `plan` | Plan entry update |

Sections are `identity`, `tone`, `objectivity`, `tool_usage`, `efficient_tools`,
`coordination`, `conventions`, `completion`, and `after_instructions`. A section must occur in
the selected template. A known section absent from an explicit target is
ignored with a warning. Research and general prompts also have identity and
tone sections. Omitting `prompt` in `set_prompt` targets only `system`.
Additive hints without `prompt` target all conversational prompts that contain
the section.

Use `content = ""` to remove default section text or supply an empty template.
Use [`register_prompt_hint`](/docs/lua-api/#maki-api-register_prompt_hint) to add
text to a section without replacing its default. Additive hints remain in an
included section after its default is replaced.

The alphabetically last plugin wins a replacement. Within that plugin, the
last registration wins. Unloading it restores the previous owner's value or
the built-in default. Complete templates and section overrides compose after
all registrations are resolved.

Whole templates and default section replacements take static strings.
Identity and tone also accept functions. Changed values arrive through context
updates. Unloading the last override tells the model that it no longer applies.
Changes to the date, working directory, or project instructions also use
context updates, including with a complete main template. Changing the static
system or plan replacement policy starts an announced new request frame.
A changed plan prompt applies when the agent next enters plan mode.
Side questions use the stored frame when one exists.
`--system-prompt` wins over a plugin's main template.

Prompt text does not change tool permissions, plan-mode restrictions, or
instruction-file discovery. Select tools through plugin configuration and
keep permission rules in their existing configuration.

## Instruction files

At session start Maki walks from the project git root down to the working directory (no `.git` root, only the cwd). In each directory it loads **one** project instruction file, first match wins:

| Order | File |
|------|------|
| 1 | `AGENTS.md` |
| 2 | `CLAUDE.md` |
| 3 | `.github/copilot-instructions.md` |
| 4 | `COPILOT.md` |
| 5 | `.cursorrules` |
| 6 | `.windsurfrules` |
| 7 | `.clinerules` |
| 8 | `CONVENTIONS.md` |
| 9 | `GEMINI.md` |
| 10 | `CODING_AGENT.md` |

After the match it always loads `AGENTS.local.md` from the same directory if present: that one is yours, keep it gitignored. Closer directories win on conflicts. Finally one global `~/.config/maki/AGENTS.md` for preferences that follow you across projects.

```
~/repo/AGENTS.md           loaded (root)
~/repo/AGENTS.local.md     loaded (yours, gitignored)
~/repo/api/CLAUDE.md       loaded when cwd is ~/repo/api, wins over root
~/repo/web/AGENTS.md       not loaded yet...
~/.config/maki/AGENTS.md   loaded (global)
```

That `web/AGENTS.md` is not dead weight. The first time the agent `read`s a file under a subdirectory whose instruction file was never loaded, Maki pulls it in. Monorepo rules live next to the code they govern and cost nothing until someone works there.

Put coding conventions, repo quirks, and off-limits directories in these files. Keep them short; the next section explains why.

### Your own file list

The table above is the default. `instructions.files` in the global `~/.config/maki/init.lua` replaces it, and `instructions.overrides` narrows it per checkout. Both are personal settings, so a project `init.lua` cannot set them:

```lua
maki.setup({
    -- Only load CLAUDE.md, wherever it exists:
    instructions = {
        files = { "CLAUDE.md" },
        -- Except in this checkout, where no project file loads at all:
        overrides = {
            { remote = "github.com/example/*", files = {} },
        },
    },
})
```

An empty `files` list skips the configured project instruction files. `AGENTS.local.md` and learned `.maki/rules.md` still load. An `overrides` entry matches by `path` (a glob against the project root) or by `remote` (a glob against the project's git remotes, normalized to `host/path`); an entry with neither matches every project. The first matching entry wins, and one that sets no `files` still ends the search. See [configuration](/docs/configuration/#instructions).

## Learning from corrections

Run `/reflect` after correcting a mistake and applying its working fix. Optional
arguments describe the correction, for example `/reflect use std::path::Path,
not std::bad::Path`. A rewind preserves a compact discarded trajectory for the
same session, so a later reflection can include the rejected attempt.

The configured weak model tier sees bounded failure, correction, and final-source
snippets. It proposes one operational rule or a regex/tree-sitter guard. Maki
rejects unsupported patterns, ungrounded examples, platitudes, and over-budget
rules before saving. A guard must match the failed example and accept the fix.

Behavioral rules append to `.maki/rules.md` and reach the current session through
an append-only notice. Later sessions load them beside project instructions.
Each rule is limited to 40 words and 240 UTF-8 bytes. The file has a total budget
of 512 estimated tokens.

Guards live in `.maki/guards.lua` as versioned JSON inside a Lua string literal.
The file is parsed as data, never executed. Built-in edit and write paths reject
new matches before changing files, including after concurrent AST reconciliation.
Unchanged baseline matches do not block unrelated edits. Invalid stored policy
fails closed. Shell commands and direct plugin filesystem calls do not use this
pre-write seam.

## Four places to put knowledge

All four end up in context, but at different times and prices:

| | Loaded | Costs | Good for |
|---|--------|-------|----------|
| `AGENTS.md` | every session | every request | short rules: conventions, build commands, no-go areas |
| [Skills](/docs/skills/) | when the agent picks one | a description line until then | long playbooks: release process, plugin authoring |
| Memory | when the agent recalls a tag | tag names until then | gotchas the agent learns while working |
| [Commands](/docs/commands/) | when you type `/name` | nothing until invoked | prompts you keep retyping |

Rule of thumb: when `AGENTS.md` grows past a screen, the new material probably wants to be a skill. `AGENTS.md` is a tax on every request; a skill is a tax only on the sessions that need it.

## Pointing at a file with `@`

Naming the file saves the agent a search, which costs a tool call and a few hundred tokens. Type `@` in the chat input to open a completion popup, ranked like the `Ctrl+S` file picker:

```
> explain @maki-ui/src/app/mo
                ╭─────────────────────────────────╮
                │ maki-ui/src/app/mod.rs          │
                │ maki-ui/src/app/model.rs        │
                ╰ ↑/↓ move Enter insert Esc close ╯
```

| Key | Action |
|-----|--------|
| `↓`, `Ctrl+N` | Next row |
| `↑`, `Ctrl+P` | Previous row |
| `Enter` | Insert the highlighted path |
| `Esc` | Close the popup |

The popup takes these keys only while it is open. Otherwise `↑` and `↓` still walk the input history and `Ctrl+P` still opens `/sessions`. The characters your query matched are highlighted the way the file picker highlights them. Keep typing to narrow the list. A space ends the mention, so an email address does not open the popup. Moving the caret out of the mention closes it. With no match, `Enter` closes the popup without sending. While the agent is working, the first `Esc` only closes the popup, and after that `Esc` stops the turn as usual.

The inserted path is plain text in your message. Nothing is attached or read until the agent calls `read`.

The popup is on by default. To turn it off, set this in `init.lua`:

```lua
maki.setup({
  plugins = {
    completion = { enabled = false },
  },
})
```

On a large repository the first index walk takes a moment. The popup shows `scanning…` and fills in when the walk finishes. If the walk has not reported back after a few seconds, it shows `no matches`. Other options are under `plugins.completion` in [configuration](/docs/configuration/).

Plugins can add their own entries to the popup, such as issues after `#` or people after `@`. See [completion sources](/docs/hooks/#completion-sources).

## Completing a path with `Tab`

The `@` popup searches the file index. `Tab` completes the path you are typing, so you can point at a file by its real path without leaving the keyboard. Put the caret in a path token and press `Tab`:

```
> read F:/Some
       ╭─────────────────────────────────╮
       │ F:/SomeApp/                     │
       │ F:/SomeLib/                     │
       ╰ ↑/↓ move  Tab insert  Esc close ╯
```

`Tab` lists the folder the token points at when the token looks like a path, and toggles plan mode when it does not. A token counts as a path when it has a separator, a leading `~`, a leading `.`, a leading `/`, or a drive letter. Directories come first, each with a trailing `/`. `~/` is your home, `./` and `../` are relative to the session's working directory, and `F:/` is a Windows drive root.

| Key | Action |
|-----|--------|
| `↓`, `Ctrl+N` | Next row |
| `↑`, `Ctrl+P` | Previous row |
| `Tab`, `Enter` | Insert the highlighted entry |
| `Esc` | Close the popup |

While the popup is up it takes these keys, so `Tab` inserts a row rather than toggling mode. The popup closes when you move the caret out of the token, edit the input, switch sessions, or switch the focused task. The plugin is on by default, and its options are under `plugins.tabcomplete` in [configuration](/docs/configuration/).

## Rewinding chat and code

Press `Esc` twice while idle to select an earlier prompt. `Enter` restores chat
and, with checkpoints enabled, code. `Tab` restores chat only. The selected
prompt returns to the input for revision.

Checkpoints are off by default. Use `/checkpoint` to toggle them for the current
session or set `checkpoint = true` under `[agent]` in your configuration.

In Git projects with checkpoints enabled, Maki saves the working tree before
the first file-writing or shell tool of each turn under
`refs/maki/snapshots/<session-id>/<turn-id>` in the project repository. These
commits do not move `HEAD` or enter branch history. A full rewind restores the
original Git index as well as file contents, preserving staged changes and
pre-existing untracked files. It removes recorded session-created files and
prunes later snapshot refs. It does not run a blanket `git clean`.

Restoration waits for active file mutations. Tasks from the discarded timeline
cannot write afterward. A failed restoration leaves the chat unchanged. Outside
a Git repository, Maki saves checkpoints at turn end.


## When the window fills

Long sessions eventually approach the model's context limit. Maki reserves a slice of the window (`agent.compaction_buffer`, default 20%) and before running out it summarizes the older turns and continues from the summary.

- `/compact` compacts now. `/compact keep the repro steps` steers that one summary.
- `agent.compaction_instructions` steers every summary.
- `/usage` shows where the tokens went.
- `MAKI_DISABLE_AUTOCOMPACT=1` turns off automatic compaction. `/compact` still works.

The [compaction tier](/docs/providers/) model writes the summary when one is set. Maki asks once more when a summary comes back empty or cut off, and a second empty one leaves the session as it was. To write summaries your own way, see the [`agent.compact`](/docs/hooks/#agent-compact) slot.

A plugin can also let the model compact on its own: wrap [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact) in a `compact` tool, and Maki compacts before the next request.

With `agent.progressive_compaction = true`, automatic compaction can replace older, large tool results with previews and `output_search` references. Maki estimates the reduced prompt before starting a fresh window. If it still needs space, it uses the usual compaction strategy. Manual compaction, custom summary layers and eligible warm-cache summary requests keep their normal behavior.

To store large outputs earlier, set `agent.spill_threshold_tokens` or `agent.spill_remaining_context_percent`. Both default to zero (off). The estimates use output bytes and the available context at dispatch. Concurrent calls can see the same remaining space. Tool exclusions and the global spill switch still apply.

### Archives

Compaction replaces the older turns in the session's on-disk log with the summary. Before the rewrite, Maki parks the previous log at `sessions/archive/<session-id>/<n>.jsonl` in the [state directory](/docs/configuration/#directory-layout), with its subagent transcripts and tool output. Archives stay until you delete the session. The highest number is the newest.

`maki session compress <session-id>` compresses closed windows to `.jsonl.zst` and verifies each copy before removing the original. It leaves the active log alone. Older builds cannot see compressed windows and may reuse their numbers. Decompress them with `zstd -d` before downgrading or following the manual recovery steps below.

An uncompressed archive is a complete session file, so `jq` or an editor reads it as it is. To open one in Maki, put it in place of the live log. Move the live log out of the way first:

```sh
cd ~/.local/state/maki/sessions
mv <session-id>.jsonl <session-id>.jsonl.bak
cp archive/<session-id>/<n>.jsonl <session-id>.jsonl
maki -r <session-id>
```

### Window size

`/context` shows the window, estimated contributions from the prompt, tools and messages, and recorded cache usage. Estimates can differ from provider token counts. A smaller window compacts sooner, which keeps each request cheaper.

- `/context 50000` caps this session. The cap survives resume and model switches, and a new session starts without it. `/context default` clears it.
- `/context model 256000` sets the window of the current model in `providers.toml`. `/context model default` removes it.

The same window can be set in config:

| Where | Effect |
|-------|--------|
| `context_window` on a model row in [`providers.toml`](/docs/providers/#providers-toml) | That model's window, above or below what the provider reports. Ollama and llama.cpp keep the number their server reports |
| `context_window` on a provider in `providers.toml` | Ceiling for that provider's models without a row |
| `context_window` in [`maki.setup`](/docs/configuration/) | Ceiling for every provider that sets none |
| `/context <tokens>` | Ceiling for this session, on top of the above |

## Background tasks

The [`task`](/docs/tools/#task) tool has a `background` input. To make every task wait for its subagent, turn it off:

```lua
maki.setup({
    plugins = {
        task = { allow_background = false },
    },
})
```

With `background = true` the tool answers right away and the parent keeps working. To wait, the parent ends its turn. When the subagent is done, its result arrives as a notice that wakes the parent. Structured output and the partial output of an interrupted run come back the same way.

The receipt names the task id. The parent can pass it to `task_message` to tell a running task something new, like a fresh lead or "wrap up now". The task reads it after its current step as a message from its parent, not the user, and a task still waiting for a slot reads it with its first prompt. Only the chat that started a task can reach it, and a stopped or finished task refuses.

If a failed task has a checkpoint, its error gives a resume id. Once the problem clears, the parent can call `task` with `{"resume":"<id>", "description":"resume", "prompt":"new instructions"}` to continue from the saved messages and tool results. `description` is required by the schema but ignored on resume. Use `prompt` for new instructions or `background: true` to let the parent keep working. Each attempt gets a new task id. Only the original parent can use the checkpoint, and only once. Unused checkpoints expire when you leave the session or reload Maki.

Tasks started in one `batch` move together. The batch id reaches all of them at once, and each task also has an id of its own. See [Background Tasks](/docs/background-tasks/#let-the-model-start-tasks).

To stop a task, open `/tasks`, select it, and press Ctrl+S. The parent still gets the result on its next turn, but the notice does not wake it.

`/tasks` lists the session's jobs that a plugin started with `shared = true`, running ones first and exited ones after them. Ctrl+S kills a running one the same way; Ctrl+R filters the jobs down to the running ones.

Background and blocking tasks share `plugins.task.max_concurrent`. Plan mode still blocks its file writes. [Background Tasks](/docs/background-tasks/) covers permission prompts, what stops a task, and headless runs.

### Concurrent edits

Task subagents acquire qualified AST symbol locks before built-in edits. Two
tasks can change different functions or methods in one file. Maki reconciles
their cached read baselines by symbol, so line-count changes in one function do
not redirect another task's numbered edit. A conflicting edit reports the
holder, task intent, symbol, and path before writing.

Locks last until the task completes, stops, or is rewound. Structural changes,
ambiguous declarations, and unsupported languages conservatively lock the whole
file. Whole-file writes retain strict stale-read checks. Main-agent edits check
active task claims but do not retain their own symbol locks. These claims cover
the built-in edit and write tools, not arbitrary shell commands or external
editors.

Related: [Token Economy](/docs/token-economy/) for why all this frugality exists, [Configuration](/docs/configuration/) for the knobs.
