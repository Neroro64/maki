local Board = require("board")
local Store = require("store")

local DESCRIPTION =
  [[Maintain a revision-fenced task board alongside the human orchestration ledger in .maki/orchestrate/<run>/. Set path to .maki/orchestrate/<run>/board.json. One board per run. Use the read tool on the board file if it already exists, then use action read; every mutation requires the current revision. Add tasks only after dependencies exist; declare owner, relative literal scopes and at least one named bash or pwsh verification check. Claim only ready tasks. Verify by explicitly supplying the exact declared tool and command: it runs through normal tool permissions, never from stored state alone. Complete only after all checks pass. Scope overlaps are advisory, not locks. An interrupted verification remains running; inspect it and explicitly recover after confirming it stopped. The board does not replace plan.md, notes.md or worker briefs.]]

local function error_result(err)
  return { llm_output = "error: " .. tostring(err), is_error = true }
end

local function encode(board)
  local result, err = maki.json.encode(Board.view(board))
  if not result then
    return error_result(err)
  end
  return result
end

local function handler(input, ctx)
  local root = maki.uv.cwd()
  if not root then
    return error_result("cannot resolve working directory")
  end
  local path, err = Store.path(root, input.run)
  if not path then
    return error_result(err)
  end
  if
    type(input.path) ~= "string"
    or maki.fs.normalize(maki.fs.abspath(input.path)) ~= maki.fs.normalize(maki.fs.abspath(path))
  then
    return error_result("path must name the board.json for this run")
  end
  if input.action == "read" then
    local board
    board, err = Store.read(path)
    if not board then
      return error_result(err)
    end
    return encode(board)
  end
  local board
  board, err = Store.change(path, function(state)
    return Board.apply(state, input)
  end, maki.async.on_cancel)
  if not board then
    return error_result(err)
  end
  if input.action ~= "verify" then
    return encode(board)
  end
  local attempt = board.running.attempt
  local command_input = { command = input.command, description = "Run board verification" }
  local output, dispatch_err =
    maki.agent.call_tool(ctx, input.tool, command_input, { output_mode = "compact", spill = true })
  board, err = Store.change(path, function(state)
    return Board.finish(state, attempt, output, dispatch_err)
  end, maki.async.on_cancel)
  if not board then
    return error_result(err)
  end
  if dispatch_err then
    local view = encode(board)
    if type(view) ~= "string" then
      return view
    end
    return { llm_output = "Verification failed; result recorded.\n" .. view, is_error = true }
  end
  return encode(board)
end

maki.api.register_tool({
  name = "task_board",
  kind = "execute",
  permission = "fs_write",
  mutable_path = "path",
  permission_scopes = "path",
  audiences = { "main" },
  description = DESCRIPTION,
  schema = {
    type = "object",
    required = { "run", "path", "action" },
    properties = {
      path = { type = "string", description = "The .maki/orchestrate/<run>/board.json path" },
      run = { type = "string", description = "Existing human ledger run identifier, or a new run identifier" },
      action = {
        type = "string",
        enum = { "read", "add", "dependencies", "claim", "verify", "complete", "recover" },
      },
      revision = { type = "integer", description = "Current board revision; required except for read" },
      task = { type = "string", description = "Task identifier" },
      title = { type = "string", description = "Task title for add" },
      owner = { type = "string", description = "Assigned owner for add, claim, verify and complete" },
      dependencies = {
        type = "array",
        items = { type = "string" },
        description = "Existing task IDs; replace on dependencies action",
      },
      scopes = {
        type = "array",
        items = { type = "string" },
        description = "Literal project-relative file or directory paths; advisory only",
      },
      checks = {
        type = "array",
        description = "Required named command checks for add",
        items = {
          type = "object",
          required = { "id", "tool", "command" },
          properties = {
            id = { type = "string" },
            tool = { type = "string", enum = { "bash", "pwsh" } },
            command = { type = "string" },
          },
        },
      },
      check = { type = "string", description = "Declared check ID for verify" },
      tool = { type = "string", enum = { "bash", "pwsh" }, description = "Must match the declared check" },
      command = { type = "string", description = "Explicit command; must match the declared check" },
    },
  },
  handler = handler,
})
