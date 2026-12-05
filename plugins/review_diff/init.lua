local ERROR_PREFIX = "review_diff error: "
local SECTION_PREFIX = "# "
local BYTES_PER_KIB = 1024

local function sections(report)
  local found, line = {}, 0
  for text in report:gmatch("([^\n]*)\n") do
    line = line + 1
    if text:sub(1, #SECTION_PREFIX) == SECTION_PREFIX then
      found[#found + 1] = string.format("  line %d: %s", line, text)
    end
  end
  return found, line
end

local function failure(err)
  return { llm_output = ERROR_PREFIX .. tostring(err), is_error = true }
end

maki.api.register_tool({
  name = "review_diff",
  kind = "read",
  permission = "fs_read",
  audiences = { "main", "research_sub", "general_sub", "interpreter" },
  description = [[Write a compact, call-graph ordered review of a git change to a temp file and return its path, never the diff itself.

- Use to review larger changes spanning multiple files; a single small edit is cheaper with `git diff`.
- Built by logidiff (tree-sitter symbols, call/contract graphs at both revisions). Supported: Rust, Python, TS/TSX, JS/JSX, Go, C#, C, C++; other files fall back to file-level hunks.
- Report: a summary line, `# review tree` (entry points with callees indented; `~` changed, `+` added, `-` removed, `>` moved, `=` unchanged context), then `# diffs` with one `## <glyph> <symbol>  <file>:<start>-<end>` section per changed symbol and `@@ -base,len +head,len @@` hunks in file line numbers.
- Read the tree first, then bounded windows of the diffs; grep `^## ` in the report to locate a symbol.]],
  schema = {
    type = "object",
    additionalProperties = false,
    properties = {
      base = { type = "string", description = "Base revision (default HEAD)." },
      head = { type = "string", description = "Head revision, or worktree for the working tree including untracked non-ignored files (default worktree)." },
      path = { type = "string", description = "Directory inside the repository (default: cwd)." },
      tests = { type = "boolean", description = "Include test symbols (default true)." },
    },
  },
  examples = {
    { base = "main" },
    { base = "HEAD~3", head = "HEAD", tests = false },
  },
  handler = function(input)
    local report, err = maki.review.compact({
      base = input.base,
      head = input.head,
      path = input.path,
      tests = input.tests,
    })
    if not report then
      return failure(err)
    end
    local path, retain_err = maki.fn.retain_output(report)
    if not path then
      return failure(retain_err)
    end
    local found, lines = sections(report)
    return table.concat({
      report:match("^[^\n]*"),
      string.format("Report: %s (%d lines, %d KiB)", path, lines, math.ceil(#report / BYTES_PER_KIB)),
      "Sections:",
      table.concat(found, "\n"),
    }, "\n")
  end,
})
