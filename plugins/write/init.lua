local shorten_path = require("maki.shorten_path")
local ToolView = require("maki.tool_view")
local edit_policy = require("maki.edit_policy")

local DESCRIPTION = [[Write content to a file, replacing existing content.

- Creates parent directories if needed.
- Always read the file first before writing.
- NEVER create files unless absolutely necessary - prefer editing existing files.
- NEVER proactively create documentation files (*.md) or README files. Only create documentation files if explicitly requested by the User.]]

local function write_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.write) or 5, keep = "head" }
end

local function build_view(content, path, ctx)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, write_view_opts(ctx))
  view:set_highlight(content, path:match("%.([^%.]+)$") or "")
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

maki.api.register_tool({
  name = "write",
  kind = "edit",
  mutable_path = "path",
  permission = "fs_write",
  permission_scopes = "path",
  audiences = { "main", "general_sub", "interpreter" },
  description = DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      content = {
        type = "string",
        description = "The complete file content to write",
        required = true,
      },
      append = {
        type = "boolean",
        description = "Add content to the end of the file instead of replacing it",
      },
    },
  },

  header = function(input, ctx)
    local buf = maki.ui.buf()
    buf:line({ { shorten_path(input.path or "", ctx and ctx:cwd() or nil), "path" } })
    return buf
  end,

  restore = function(input, output, _is_error, ctx)
    local content = input.content or ""
    if content == "" then
      return ToolView.restore(output, write_view_opts(ctx))
    end
    return build_view(content, input.path or "", ctx)
  end,

  handler = function(input, ctx)
    local raw = input.path
    if not raw then
      return { llm_output = "error: path is required", is_error = true }
    end
    local content = input.content
    if not content then
      return { llm_output = "error: content is required", is_error = true }
    end

    local path = ctx:abspath(raw)
    local metadata, metadata_err = maki.fs.metadata(path)
    if metadata_err then
      return { llm_output = "read error: " .. tostring(metadata_err), is_error = true }
    end
    local before = ""
    if metadata then
      local read_err
      before, read_err = maki.fs.read(path)
      if read_err then
        return { llm_output = "read error: " .. tostring(read_err), is_error = true }
      end
    end
    local after = input.append and (before .. content) or content
    local ok, policy_err = edit_policy.check(ctx, path, before, after)
    if not ok then
      return { llm_output = policy_err, is_error = true }
    end

    local parent = maki.fs.dirname(path)
    if parent then
      local _, mkdir_err = maki.fs.mkdir(parent, { parents = true })
      if mkdir_err then
        return { llm_output = "write error: " .. mkdir_err, is_error = true }
      end
    end

    local _, write_err = maki.fs.write(path, after)
    if write_err then
      return { llm_output = "write error: " .. tostring(write_err), is_error = true }
    end

    local byte_count = #content
    local rel = shorten_path(path, ctx:cwd())
    local llm_output = string.format("wrote %d bytes to %s", byte_count, rel)
    if input.append then
      llm_output = string.format("appended %d bytes to %s", byte_count, rel)
      local meta = maki.fs.metadata(path)
      if meta then
        llm_output = string.format("%s (file now %d bytes)", llm_output, meta.size)
      end
    end
    local annotation = string.format("%d bytes", byte_count)

    return {
      llm_output = llm_output,
      body = build_view(content, path, ctx),
      annotation = annotation,
      written_path = path,
    }
  end,
})
