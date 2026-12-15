local dir_listing = require("maki.dir_listing")
local indexer = require("indexer")
local output_limits = require("maki.output_limits")
local ToolView = require("maki.tool_view")
local shorten_path = require("maki.shorten_path")

local TRUNCATED_SUFFIX = indexer.TRUNCATED_SUFFIX
local TRUNCATED_INFIX = " more truncated]"
local FILE_CUT_HINT = "index has no depth or symbol filter; use read with offset/limit on the"
  .. " line numbers above, or grep for the symbol you need."
local DIR_CUT_HINT = "index lists one directory at a time; use glob with a pattern, or list a subdirectory."

local opts = maki.api.register_options(output_limits.extend({
  max_file_size_mb = { default = 2, min = 1, desc = "Refuse to index files larger than this many MB." },
}))

local function split_trailing_range(line)
  local pos = line:find(" %[%d[%d%-,]*%]$")
  if not pos then
    return nil, nil
  end
  return line:sub(1, pos - 1), line:sub(pos + 1)
end

local function is_section_header(line)
  if line:sub(1, 1) == " " then
    return false
  end
  local trimmed = line:match("^(.-)%s*$")
  if trimmed:sub(-1) == ":" then
    return true
  end
  local body = split_trailing_range(trimmed)
  return body ~= nil and body:sub(-1) == ":"
end

local function infer_line_meta(line)
  if line == "" then
    return nil
  end
  if is_section_header(line) then
    local body, range = split_trailing_range(line)
    if range then
      return { tag = "section", body = body .. " ", range = range }
    end
    return { tag = "section" }
  end
  if
    line:sub(-#TRUNCATED_SUFFIX) == TRUNCATED_SUFFIX
    or (line:match("^%s*%[") and line:sub(-#TRUNCATED_INFIX) == TRUNCATED_INFIX)
  then
    return { tag = "dim" }
  end
  local body, range = split_trailing_range(line)
  if range then
    return { body = body, range = range }
  end
  return nil
end

local function render_skeleton(view, text, meta)
  local hl_entries = {}
  for line_nr, line in ipairs(maki.split(text:gsub("\n+$", ""), "\n")) do
    local m = (meta and meta[line_nr]) or infer_line_meta(line)
    if line == "" then
      view:append("")
    elseif m and m.tag == "section" then
      if m.range then
        view:append({ { m.body, "section" }, { m.range, "line_nr" } })
      else
        view:append({ { line, "section" } })
      end
    elseif m and m.tag == "dim" then
      view:append({ { line, "dim" } })
    elseif m and m.range then
      view:append({ { m.body }, { " " }, { m.range, "line_nr" } })
      hl_entries[#hl_entries + 1] = { idx = #view.all_lines, text = m.body, range = m.range }
    else
      view:append({ { line } })
      hl_entries[#hl_entries + 1] = { idx = #view.all_lines, text = line }
    end
  end
  return hl_entries
end

local function apply_highlights(view, hl_entries, ext)
  if #hl_entries == 0 then
    return
  end
  local texts = {}
  for _, e in ipairs(hl_entries) do
    texts[#texts + 1] = e.text
  end
  local highlighted = maki.ui.highlight(table.concat(texts, "\n"), ext, { independent = true })
  if not highlighted then
    return
  end
  for i, e in ipairs(hl_entries) do
    local hl_spans = highlighted[i]
    if hl_spans then
      local new_line = {}
      for _, span in ipairs(hl_spans) do
        new_line[#new_line + 1] = span
      end
      if e.range then
        new_line[#new_line + 1] = { " " }
        new_line[#new_line + 1] = { e.range, "line_nr" }
      end
      view:update_line(e.idx, new_line)
    end
  end
  view:flush()
end

local function render_index(skeleton, ctx, ext, line_meta)
  local tol = ctx:tool_output_lines()
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, {
    max_lines = (tol and tol.index) or 0,
    keep = "head",
  })
  buf:on("click", function()
    view:toggle()
  end)
  local hl_entries = render_skeleton(view, skeleton, line_meta)
  view:finish()

  if ext then
    maki.async.run(function()
      apply_highlights(view, hl_entries, ext)
    end)
  end
  return buf
end

-- Charges the note to the byte budget, so the cut never grows past what the limits promise.
local function bound_output(text, hint, ctx)
  local max_lines, max_bytes = output_limits.resolve(opts, ctx)
  if not max_bytes then
    return text
  end
  local note = "\n\n[output cut: " .. hint .. "]"
  local cut = output_limits.cut_middle(text, max_lines, max_bytes - #note)
  if cut == text then
    return text
  end
  return cut .. note
end

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Use **index** first only for the supported file types listed in its description, then **read** with offset/limit for the section needed. Skip index for unsupported types (including PowerShell .ps1/.psm1/.psd1); locate relevant lines with **grep**, then use bounded **read**. Directories remain supported.",
})

maki.api.register_prompt_hint({
  slot = "efficient_tools",
  content = "index",
})

maki.api.register_tool({
  name = "index",
  permission = "fs_read",
  kind = "read",
  description = [[
Return a compact overview of a source file: imports, type definitions, function signatures, and structure with their line numbers surrounded by []. ~70-90% more efficient than reading the full file.

- For supported files, use this FIRST to understand structure before read with offset/limit.
- Directories return a sorted listing, not a recursive source index.
- Unsupported file types (including PowerShell .ps1/.psm1/.psd1) cannot be indexed. Skip index: use grep to locate relevant lines, then read with offset/limit; do not read the entire file just to discover its structure.
- Supported file types (case-sensitive extensions and exact filenames): ]] .. indexer.SUPPORTED_FILE_TYPES .. ".",

  schema = {
    type = "object",
    properties = {
      path = { type = "string", description = "Absolute path to a supported file or a directory", required = true },
    },
  },
  header = function(input, ctx)
    local buf = maki.ui.buf()
    buf:line({ { shorten_path(input.path or "", ctx and ctx:cwd() or nil), "path" } })
    return buf
  end,
  restore = function(input, output, is_error, ctx)
    if is_error then
      return nil
    end
    local meta = input.path and maki.fs.metadata(input.path :: string)
    if meta and meta.is_dir then
      return dir_listing.view(output, ctx)
    end
    local ext = input.path:match("%.([^%.]+)$") or ""
    return render_index(output, ctx, ext)
  end,
  handler = function(input, ctx)
    local path: string? = input.path
    if not path then
      return { llm_output = "error: path is required", is_error = true }
    end

    local meta = maki.fs.metadata(path)
    if not meta then
      return { llm_output = "error: path not found: " .. path, is_error = true }
    end
    if meta.is_dir then
      local listing, err = dir_listing.list(path, ctx)
      if not listing then
        return { llm_output = "error: " .. tostring(err), is_error = true }
      end
      return {
        llm_output = bound_output(listing.text, DIR_CUT_HINT, ctx),
        body = dir_listing.view(listing.text, ctx),
        annotation = listing.count .. " entries",
      }
    end

    local lang, ext = indexer.language_for_path(path)
    if not lang then
      local file_type = ext and ("." .. ext) or "(no extension)"
      return {
        llm_output = "Unsupported file type: " .. file_type .. ". Skip index for this type; use grep to locate relevant lines, then read with offset/limit.",
        is_error = true,
      }
    end

    local max_file_size = opts.max_file_size_mb * 1024 * 1024
    if meta and meta.size > max_file_size then
      return {
        llm_output = "error: File too large ("
          .. meta.size
          .. " bytes, max "
          .. max_file_size
          .. "). Use read with offset/limit instead.",
        is_error = true,
      }
    end

    local source, err = maki.fs.read(path)
    if not source then
      return { llm_output = "error: " .. err, is_error = true }
    end

    local skeleton, line_meta = indexer.index_source(source, lang)
    if not skeleton then
      return { llm_output = "error: " .. tostring(line_meta), is_error = true }
    end

    local highlight_ext = ext or indexer.LANG_TO_EXT[lang] or ""
    return {
      llm_output = bound_output(skeleton:gsub("\n+$", ""), FILE_CUT_HINT, ctx),
      body = render_index(skeleton, ctx, highlight_ext, line_meta),
    }
  end,
})
