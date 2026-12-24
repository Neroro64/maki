+++
title = "Tools"
weight = 4
[extra]
group = "Reference"
+++

# Tools

Maki ships with 38 built-in tools in this reference (37 on by default, 1 opt-in via plugin options). Tools marked **opt-in** are off until you enable them under `plugins` in [Configuration](/docs/configuration/).

**Permission** is the [plugin permission](/docs/lua-api/#plugin-permissions) a tool declares. A plugin must hold it to [hook](/docs/hooks/#rules) the tool or to give the tool to a `maki.agent` session. A tool marked none reaches nothing past the conversation. A tool marked undeclared may reach anything, so it costs every permission except `agent` and `input`.

## File Operations

### `bash` {#bash}

Execute a bash command.
Commands run in the session's working directory (see Environment) by default.

**Permission:** `run`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `background` | boolean | no |  | Run in the background. The result arrives as a message. Prefer for slow commands whose result your next step doesn't need. |
| `command` | string | yes |  | The bash command to execute |
| `description` | string | no |  | What the command does in 3-5 words, not the command itself |
| `tail` | integer | no |  | Return only the last N output lines, retaining the full capture |
| `timeout` | integer | no | 120 | Timeout in seconds |
| `workdir` | string | no | cwd | Working directory |

### `list` {#list}

List directory contents. Returns entry names sorted alphabetically, directories first with a trailing /.

**Permission:** `fs_read`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | yes | Absolute path to the directory |

### `read` {#read}

Read a file. Returns contents with line numbers (1-indexed).

**Permission:** `fs_read`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `limit` | integer | yes | Max number of lines to read. Use 0 to read until end of file (capped at 2000 lines). |
| `offset` | integer | no | Line number to start from (1-indexed, default 1). Negative counts from the end: -20 starts at the 20th line from the end. |
| `path` | string | yes | Absolute path to the file |

### `write` {#write}

Write content to a file, replacing existing content.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `append` | boolean | no | Add content to the end of the file instead of replacing it |
| `content` | string | yes | The complete file content to write |
| `path` | string | yes | Absolute path to the file |

### `edit` {#edit}

Replace an exact string match in a file.

**Permission:** `fs_write`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `new_string` | string | yes |  | Replacement string |
| `old_string` | string | yes |  | Exact string to find (must match uniquely unless replace_all is true) |
| `path` | string | yes |  | Absolute path to the file |
| `replace_all` | boolean | no | false | Replace all occurrences |

### `multiedit` {#multiedit}

Make multiple find-and-replace edits to a single file atomically.
Prefer this over edit when making multiple changes to the same file.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `edits` | array | yes | Array of edit operations to apply sequentially |
| `path` | string | yes | Absolute path to the file |

### `edit_lines` {#edit_lines}

Edit lines by number. Replaces lines from `start` to `end` (inclusive) with `new_string`. Use empty `new_string` to delete a range. `expect` is the current text of line `start`: line numbers from before your last edit of the file are stale, and a mismatch refuses the edit. Do not use with the batch tool.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `end` | integer | yes | Last line, inclusive |
| `expect` | string | yes | Current text of line `start`, indentation optional |
| `new_string` | string | yes | Replacement text |
| `path` | string | yes | Absolute path to the file |
| `start` | integer | yes | First line (1-indexed) |

### `insert_lines` <span class="badge badge-optin">opt-in</span> {#insert_lines}

Insert `new_string` after line `line`, or at the top with 0. Only include new lines, never lines already in the file. Do not use with the batch tool.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `line` | integer | yes | Line number to insert after (1-indexed). Use 0 to insert at the top. |
| `new_string` | string | yes | Text to insert |
| `path` | string | yes | Absolute path to the file |

### `glob` {#glob}

Find files by glob pattern.

**Permission:** `fs_read`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `path` | string | no | cwd | Directory to search in |
| `pattern` | string | yes |  | Glob pattern (e.g. **/*.rs, src/**/*.ts) |

### `grep` {#grep}

Search file contents using regex.

**Permission:** `fs_read`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `context_after` | integer | no |  | Context lines after match |
| `context_before` | integer | no |  | Context lines before match |
| `count` | boolean | no |  | Return how many lines match in each file instead of the lines |
| `exclude` | string | no |  | Regex; skip matching lines that also match it (e.g. ^\s*//) |
| `include` | string | no |  | File glob filter (e.g. *.c, or !**/tests/** to leave files out) |
| `limit` | integer | no |  | Max match groups to return |
| `path` | string | no | cwd | Directory to search in |
| `pattern` | string | yes |  | Regex pattern |

### `index` {#index}

Return a compact overview of a source file: imports, type definitions, function signatures, and structure with their line numbers surrounded by []. ~70-90% more efficient than reading the full file.

**Permission:** `fs_read`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | yes | Absolute path to a supported file or a directory |

### `lsp_speculate` {#lsp_speculate}

Diagnose a candidate line replacement with a real language server, entirely in memory. Never writes the file.

**Permission:** `fs_read`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `end_line` | integer | yes | Last source line to replace (inclusive, 1-based). |
| `file_path` | string | yes | Existing source file, absolute, cwd-relative, or ~/ path. |
| `replacement_text` | string | yes | Whole-line candidate replacement; empty deletes the range. |
| `start_line` | integer | yes | First source line to replace (inclusive, 1-based). |

### `review_diff` {#review_diff}

Write a compact, call-graph ordered review of a git change to a temp file and return its path, never the diff itself.

**Permission:** `fs_read`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `base` | string | no | HEAD | Base revision. |
| `head` | string | no | worktree | Head revision, or worktree for the working tree including untracked non-ignored files. |
| `path` | string | no | cwd | Directory inside the repository. |
| `tests` | boolean | no | true | Include test symbols. |

### `view_image` {#view_image}

View an image file (png, jpeg, gif, webp) so you can actually see it; it is returned as vision input alongside the tool result. Use instead of `read` for images.

**Permission:** `fs_read`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | yes | Path to the image file |

## Execution & Control

### `batch` {#batch}

Executes multiple independent tool calls concurrently to reduce round-trips.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `tool_calls` | array | yes | Array of tool calls to execute in parallel |

### `code_execution` {#code_execution}

Execute the Monty Python subset in a sandbox where every tool is an async function, not CPython.

**Permission:** undeclared

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `code` | string | yes |  | Python code. Tools return strings, not objects, and you MUST await every call: `result = await read(path='/file', offset=1, limit=0)`. |
| `timeout` | integer | no | 30 | Script execution timeout in seconds |

### `computer` {#computer}

Control the desktop: mouse, keyboard, screenshots, clipboard.

**Permission:** `run`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `action` | string | yes |  | One of: screenshot, mouse, keyboard, position, display, clipboard, batch |
| `actions` | array | no |  | batch: ordered steps using the same action fields |
| `amount` | integer | no | 3 | mouse scroll: clicks |
| `axis` | string | no | vertical | mouse scroll: vertical \| horizontal |
| `button` | string | no | left | mouse: left \| right \| middle |
| `get` | boolean | no | true | clipboard: request text |
| `image_path` | string | no |  | clipboard: PNG file to copy onto the clipboard |
| `key` | string | no |  | keyboard: key name or combo, e.g. enter, ctrl+shift+s |
| `mouse_action` | string | no |  | mouse: move \| click \| press \| release \| scroll \| drag |
| `path` | string | no | maki state dir | File to write the screenshot to |
| `points` | array | no |  | mouse drag: absolute desktop points, start first, 2 to 128 points |
| `preview` | boolean | no | false | screenshot: attach a scaled image to the result |
| `text` | string | no |  | keyboard: literal text to type; clipboard: text to set |
| `x` | integer | no |  | mouse: absolute desktop x |
| `y` | integer | no |  | mouse: absolute desktop y |

### `pwsh` {#pwsh}

Execute a PowerShell command in a persistent session.

**Permission:** `run`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `command` | string | yes |  | The PowerShell command to execute |
| `description` | string | no |  | Short description (3-5 words) of what the command does |
| `reset` | boolean | no |  | Kill the persistent session first, discarding all state |
| `tail` | integer | no |  | Return only the last N output lines, retaining the full capture |
| `timeout` | integer | no | 120 | Timeout in seconds, including queued time |

### `question` {#question}

Use this tool when you need to ask the user questions during execution. This allows you to:
- Gather user preferences or requirements
- Clarify ambiguous instructions
- Get decisions on implementation choices as you work
- Offer choices to the user about what direction to take

**Permission:** none

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `questions` | array | yes | List of questions to ask the user |

## Agent & Knowledge

### `task` {#task}

Launch an autonomous subagent to perform tasks independently. Best combined with batch.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `background` | boolean | no | Run while you work or to unblock tasks incrementally. End your turn when idle. An idle parent normally wakes once per batch. |
| `description` | string | yes | Short description (3-5 words). Ignored on resume. |
| `ledger` | string | no | Path to a self-contained task brief, usually .maki/orchestrate/&lt;run&gt;/tasks/&lt;id&gt;.md. Include ownership, dependencies, findings and acceptance checks there. |
| `output_schema` | object | no | JSON Schema (object) the subagent's final result must match. When set, the result is returned as a validated JSON string. |
| `prompt` | string | yes | Detailed task prompt for the agent, or new instructions on resume. |
| `resume` | string | no | Failed or retained task id. Reuses the original input and tool results. |
| `retain` | boolean | no | Keep a successful worker for explicit resume by this chat's main agent. Cannot be combined with output_schema. |
| `subagent_type` | string | no | Subagent type: "research" (read-only, default) or "general" (can modify files) |
| `thinking` | any | no | Thinking: off\|adaptive\|minimal\|low\|medium\|high\|xhigh\|max\|int budget. Omit to inherit parent; capped at parent. |
| `wake_on_finish` | boolean | no | With background=true in a batch, wake the parent as soon as this task unblocks dependent work. Omit for independent results. |

### `task_stop` {#task_stop}

Stop a background task by id.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `id` | string | yes | Task id, the &lt;id&gt; of the '(task &lt;id&gt;)' tag shown when the task moved to the background |

### `task_message` {#task_message}

Message a running background subagent by id, e.g. a new fact, a changed scope or "wrap up now". It reads it after its current step.
The call needs both id and message. Set interrupt only when it must act now: it cuts the current step, running tools included.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `id` | string | yes | Task id, the &lt;id&gt; of the '(task &lt;id&gt;)' tag shown when the task moved to the background. A batch's id reaches every subagent in it |
| `interrupt` | boolean | no | Cut the current step short |
| `message` | string | yes | What the subagent should know or do |

### `task_board` {#task_board}

Maintain a revision-fenced task board alongside the human orchestration ledger in .maki/orchestrate/<run>/. Set path to .maki/orchestrate/<run>/board.json. One board per run. Use the read tool on the board file if it already exists, then use action read; every mutation requires the current revision. Add tasks only after dependencies exist; declare owner, relative literal scopes and at least one named bash or pwsh verification check. Claim only ready tasks. Verify by explicitly supplying the exact declared tool and command: it runs through normal tool permissions, never from stored state alone. Complete only after all checks pass. Scope overlaps are advisory, not locks. An interrupted verification remains running; inspect it and explicitly recover after confirming it stopped. The board does not replace plan.md, notes.md or worker briefs.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `action` | string | yes |  |
| `check` | string | no | Declared check ID for verify |
| `checks` | array | no | Required named command checks for add |
| `command` | string | no | Explicit command; must match the declared check |
| `dependencies` | array | no | Existing task IDs; replace on dependencies action |
| `owner` | string | no | Assigned owner for add, claim, verify and complete |
| `path` | string | yes | The .maki/orchestrate/&lt;run&gt;/board.json path |
| `revision` | integer | no | Current board revision; required except for read |
| `run` | string | yes | Existing human ledger run identifier, or a new run identifier |
| `scopes` | array | no | Literal project-relative file or directory paths; advisory only |
| `task` | string | no | Task identifier |
| `title` | string | no | Task title for add |
| `tool` | string | no | Must match the declared check |

### `goal_finish` {#goal_finish}

Finish the current explicitly started goal after completing its objective. Runs only a verifier explicitly configured by the user, through normal tool permissions.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|

### `todo_write` {#todo_write}

Create or update a structured todo list to track tasks.

**Permission:** none

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `todos` | array | yes | The updated todo list |

### `memory` {#memory}

Persistent, project-scoped scratchpad for learnings, patterns, decisions, and gotchas across sessions.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `command` | string | yes | - `list`: tag-grouped index, no bodies; optional `tags`.<br>- `read`: one body by `path`, or collated bodies by `tags`.<br>- `write`: create `path` with `content`, or replace its whole body and discard what was there. Optional `tags`.<br>- `append`: add `content` to the end of `path`, creating it with `tags` when missing. Refused when the note would pass the read cap, condense it with `write`.<br>- `delete`: `path`. |
| `content` | string | no | Body for write or append. For `write` this is the whole note and everything not in it is discarded. Tags go in `tags`. Never include frontmatter. |
| `path` | string | no | Relative path, e.g. 'architecture.md'. |
| `tags` | array | no | snake_case tags. Filter for list/read; assigned on write, or on append when the memory is new (defaults to the filename stem). |

### `skill` {#skill}

Load a skill that provides instructions and workflows for specific tasks.

**Permission:** `fs_read`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Name of the skill to load |

### `context_notes` {#context_notes}

Read or replace the persistent context notebook for this session. Omit text to read; supply text to replace the whole notebook; empty string clears it. The notebook survives compaction and is re-injected into context. Keep it a compact index: task state, decisions, changed files, evidence, blockers, next steps — one line per item, no copied logs or file bodies. Cap 16 KiB.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `text` | string | no | The whole new notebook. Omit to read the current one, pass "" to clear it |

### `session_index` {#session_index}

Search stored chat sessions without opening or resuming them.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `limit` | integer | no | Max rows, default 20 for search or 30 when listing. |
| `query` | string | no | Literal text to find, case-insensitive. Omit to list recent sessions. |
| `scope` | string | no | Project scope: cwd (default) or all. |

### `session_read` {#session_read}

Read the newest normalized messages of a stored session, without opening or resuming it.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `id` | string | yes | Stored session id or unique prefix. |
| `last` | integer | no | Newest message count, default 4. |

### `output_search` {#output_search}

Read or search a tool output that was stored because it was too large to keep inline.

**Permission:** undeclared

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `limit` | integer | no | Max lines returned, default 80. |
| `offset` | integer | no | 1-based first line when reading a ref. |
| `query` | string | no | Keyword query, or regex when regex is true. |
| `ref` | string | no | Stored output id such as out_03, or "list". |
| `regex` | boolean | no | Treat query as a regular expression, default false. |

## Web & Design

### `webfetch` {#webfetch}

Fetch a URL and return its contents.

**Permission:** `net`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `format` | string | no |  | Output format: markdown (default), text, or html |
| `timeout` | integer | no | 30, max 120 | Timeout in seconds |
| `url` | string | yes |  | URL to fetch (http:// or https://) |

### `websearch` {#websearch}

Search the web for real-time information using Exa AI.

**Permission:** `net`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `num_results` | integer | no | 8 | Number of results to return |
| `query` | string | yes |  | Search query |

### `browser` {#browser}

Drive a Chrome browser over the DevTools protocol.

**Permission:** `net`

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `action` | string | yes |  | One of: open, snapshot, click, type, press, scroll, screenshot, viewport, eval, status, close |
| `executable` | string | no |  | Chrome/Chromium binary path (action=open, default auto-discovered) |
| `headless` | boolean | no | true, action=open | Launch without a window |
| `height` | integer | no |  | CSS viewport height, paired with width (action=open/viewport) |
| `index` | integer | no |  | Element index from the latest snapshot (action=click/type) |
| `key` | string | no |  | Key to press, e.g. Enter (action=press) |
| `mobile` | boolean | no | false, action=open/viewport | Emulate mobile layout |
| `path` | string | no |  | File to write the PNG to (action=screenshot) |
| `source` | string | no |  | JavaScript expression (action=eval) |
| `text` | string | no |  | Text to type (action=type) |
| `url` | string | no |  | URL to open (action=open) |
| `width` | integer | no |  | CSS viewport width, paired with height (action=open/viewport) |
| `x` | integer | no |  | Horizontal scroll pixels (action=scroll) |
| `y` | integer | no |  | Vertical scroll pixels (action=scroll) |

### `design_preview` {#design_preview}

Start or reuse a local website preview using native managed processes. Auto-detects npm dev/start/serve scripts, or accepts a shell command. Returns only after the loopback HTTP URL answers without a server error. The process survives tool calls and stops on cancellation during startup, design_preview_stop, session end or plugin reload. Existing external servers are reused but never stopped. Startup errors include .maki/design/preview.log. Pass the server's actual port or URL. No port flag is injected into framework commands. For desktop applications use computer screenshots and view_image instead.

**Permission:** `run`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `command` | string | no | Shell command to start the server. Default: detected npm script. |
| `port` | integer | no | Port for the default URL. Does not change the command's listening port. |
| `url` | string | no | Actual plain HTTP loopback URL to probe and open. Default: http://localhost:&lt;preview_port&gt;. |

### `design_preview_stop` {#design_preview_stop}

Stop the dev-server process tree started by design_preview. External servers are left running.

**Permission:** `run`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|

### `design_viewports` {#design_viewports}

Read the saved responsive viewport matrix and design notes. Defaults: mobile 390x844, tablet 834x1112, desktop 1440x900. Pass viewports to replace and save the matrix in .maki/design/viewports.json. For each viewport use browser action=viewport (width, height, mobile), screenshot to a file, and view_image to inspect it. For native applications inspect computer screenshots instead of treating web viewports as desktop verification.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | no | Managed viewport file path, supplied by the plugin. Omit. |
| `viewports` | array | no | Optional replacement matrix saved for future iterations. |

### `design_note` {#design_note}

Append a design note with text and optional author, or omit text to read notes. Saved in .maki/design/notes.md across sessions. Human feedback remains available with design_viewports and /design-view.

**Permission:** `fs_write`

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `author` | string | no | Note author. Default: user. |
| `path` | string | no | Managed notes file path, supplied by the plugin. Omit. |
| `text` | string | no | Note to append. Omit to read notes. |