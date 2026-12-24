-- This plugin owns the /tasks picker over the subagents spawned here:
-- picker.lua registers the command and the keymap when this file is loaded, so
-- the two cannot be enabled apart and left pointing at each other's absence.

local ToolView = require("maki.tool_view")
local output_limits = require("maki.output_limits")
require("jobs")
require("picker")
require("stop")

local Checkpoints = require("checkpoints")
local Runner = require("runner")
-- Steering is for parents that chose background delegation, the rest should
-- not pay for the tool's definition.
if Runner.allow_background then
  require("message")
end

local DEFAULT_OUTPUT_LINES = 3
local STAT_SEP = " · "
-- A task waiting for a slot has no subagent yet, so this is the one frame the
-- plugin draws on the card itself.
local WAIT_MARK = "○ "
local WAIT_TEXT = "waiting for a free subagent slot"
local WAIT_FRAME = { { { WAIT_MARK, "dim" }, { WAIT_TEXT, "dim" } } }
local MOVED_RECEIPT = "Subagent %s"
-- The runtime tail names task_stop beside the id tag; the plugin's own line
-- anchors task_message there, where the model first learns the id.
local STEER_NOTE = ". Message it with task_message while it runs"
local FOREGROUND_NOTE = ToolView.FOREGROUND_LEAD .. "%s). Ran in the foreground.]"

local failed = {}
local CONTINUE = "Continue the original task from where you stopped."
local RESUME_HINT = ToolView.RESUME_LEAD
  .. '{"resume":%q,"description":"resume","prompt":"'
  .. CONTINUE
  .. '"}. `prompt` can carry new instructions instead.'
local NO_CHECKPOINT = "No failed task to resume or retained task with id %s in this chat."
local RETAINED_HINT = "Retained worker %s; resume it with task resume=%q."
local UNCHANGED_CONTEXT =
  "The retained worker's previous workspace observations may be stale. Re-read files and verify current state before relying on them.\n\n"
local STRUCTURED_RETAIN =
  "Structured output cannot be combined with retain; run a separate unstructured task to retain a worker."
local RETAIN_FAILED = "Worker checkpoint was not retained: %s"
local STALE_WORKSPACE = "Retained worker workspace changed; start a fresh task instead."
local RESUMING = "Retained worker is already being resumed."
local MAIN_TASK = "main"
local in_flight = {}
local active_runs = {}

maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    failed[ev.data.session_id] = nil
    local active = active_runs[ev.data.session_id]
    if active then
      for token in pairs(active) do
        token.cancelled = true
      end
    end
    active_runs[ev.data.session_id] = nil
    in_flight[ev.data.session_id] = nil
  end,
})

local description = [[Launch an autonomous subagent to perform tasks independently. Best combined with batch.

Subagent types (set via `subagent_type`):
- `research` (default): Read-only tools. For codebase exploration or gathering context.
- `general`: Full tool access. For delegating implementation work.

Notes:
- Batch independent tasks. Block if all results are needed together. Otherwise use background notices, never poll.
- Each worker starts fresh. Set `retain=true` to keep a successful worker for explicit `resume=id`; a changed workspace prevents reuse. Pass a self-contained `ledger` brief for coordinated edits. Summarize results for the user.
]]

local examples = {
  {
    description = "Find auth middleware",
    prompt = "Search the codebase for authentication middleware. Return file paths and a summary of how auth is implemented.",
  },
}

local function output_lines(ctx)
  local tol = ctx:tool_output_lines()
  return (tol and tol.task) or DEFAULT_OUTPUT_LINES
end

local function counted(count, word)
  return count .. " " .. word .. (count == 1 and "" or "s")
end

-- The answer replaces the card, so a dim line under it keeps the card's counts.
local function stats_line(card)
  local line = { { counted(card.turns, "turn") .. STAT_SEP .. counted(card.calls, "call"), "dim" } }
  if card.failed > 0 then
    line[2] = { STAT_SEP, "dim" }
    line[3] = { card.failed .. " failed", "tool_error_dim" }
  end
  return line
end

-- Standalone runs render markdown on the Rust side (format = "markdown").
-- This mirrors it for restore, batch children and a row that drew a card.
-- Only a live run knows its {card} counts, so a restored body goes without.
local function result_body(output, ctx, card)
  return ToolView.restore_markdown(output, false, {
    max_lines = output_lines(ctx),
    keep = "head",
    max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
    footer = card and { stats_line(card) },
  })
end

-- What the user sees of a failed or stopped run: the card's last {frame}, if
-- it drew one, then the reply without the notes that talk to the model. The
-- user already watched the card run where it ran. The reason goes last, where
-- a batch board looks for a child's newest row. The host writes the whole
-- reply once more under a body that lacks the reply's last line, so the view
-- keeps the tail and never cuts a line short.
local function failure_body(output, ctx, frame)
  local reason, lines = ToolView.task_reply(output)
  while #lines > 0 and not lines[#lines]:find("%S") do
    lines[#lines] = nil
  end
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, {
    max_lines = output_lines(ctx),
    keep = "tail",
  })
  if frame and #frame > 0 then
    view:set_header(frame)
  end
  for _, line in ipairs(lines) do
    view:append(line)
  end
  view:append(reason)
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

local function run_handler(input, ctx, reservation)
  local resources = {}
  local function execute()
    local sid = ctx:session_id()
    local previous, retained, starting_workspace, data
    if input.resume then
      for key in pairs(input) do
        if key ~= "resume" and key ~= "prompt" and key ~= "background" and key ~= "description" then
          return {
            llm_output = "A resumed task only accepts resume, prompt, background and description.",
            is_error = true,
          }
        end
      end
      previous = sid and failed[sid] and failed[sid][input.resume]
      if previous and previous.owner ~= ctx:task_id() then
        previous = nil
      end
      if not previous and sid then
        local load_err
        data, load_err = Checkpoints.load(sid)
        if not data then
          return { llm_output = RETAIN_FAILED:format(load_err), is_error = true }
        end
        previous = Checkpoints.get(data, input.resume, ctx:task_id())
        retained = previous ~= nil
      end
      if not previous then
        return { llm_output = NO_CHECKPOINT:format(input.resume), is_error = true }
      end
      if retained then
        local fingerprint, fingerprint_err = maki.agent.workspace_fingerprint(ctx)
        if not fingerprint then
          return { llm_output = RETAIN_FAILED:format(fingerprint_err), is_error = true }
        end
        if not Checkpoints.check(data, input.resume, ctx:task_id(), fingerprint) then
          return { llm_output = STALE_WORKSPACE, is_error = true }
        end
        if reservation.cancelled or ctx:cancelled() then
          return { llm_output = "cancelled", is_error = true }
        end
        starting_workspace = fingerprint
      end
    elseif not input.description or not input.prompt then
      return { llm_output = "A new task requires description and prompt.", is_error = true }
    elseif input.retain == true and (not sid or ctx:task_id() ~= MAIN_TASK) then
      return { llm_output = RETAIN_FAILED:format("retention requires the main session parent"), is_error = true }
    elseif input.retain == true and input.output_schema then
      return { llm_output = STRUCTURED_RETAIN, is_error = true }
    elseif input.retain == true then
      local fingerprint_err
      starting_workspace, fingerprint_err = maki.agent.workspace_fingerprint(ctx)
      if not starting_workspace then
        return { llm_output = RETAIN_FAILED:format(fingerprint_err), is_error = true }
      end
    end
    local task_input = previous and previous.input or input
    if previous and not retained and task_input.retain == true then
      local fingerprint_err
      starting_workspace, fingerprint_err = maki.agent.workspace_fingerprint(ctx)
      if not starting_workspace then
        return { llm_output = RETAIN_FAILED:format(fingerprint_err), is_error = true }
      end
    end
    local prepared, prepare_err = Runner.prepare(task_input, ctx)
    if prepare_err then
      return { llm_output = prepare_err, is_error = true }
    end

    -- Scratch, so the host never picks this empty card as the row's body when it
    -- looks for one on its own.
    local card = maki.ui.buf({ scratch = true })

    -- Opened before the slot wait, so a moved task waiting for a slot can
    -- already take messages: they ride with its first prompt.
    if previous then
      prepared.options.checkpoint = previous.checkpoint
      prepared.message = (input.prompt and input.prompt ~= "") and input.prompt or CONTINUE
      if retained then
        prepared.message = UNCHANGED_CONTEXT .. prepared.message
      end
      if prepared.capture and not retained then
        prepared.capture.value = previous.value
      end
    end
    local sess, sess_err = maki.agent.session(ctx, prepared.options)
    resources.sess = sess
    if sess_err then
      return { llm_output = prepared.error_context .. sess_err, is_error = true }
    end
    if ctx:cancelled() or (reservation and reservation.cancelled) then
      return { llm_output = "cancelled", is_error = true }
    end
    if previous and not retained then
      if not failed[sid] or failed[sid][input.resume] ~= previous then
        return { llm_output = NO_CHECKPOINT:format(input.resume), is_error = true }
      end
      failed[sid][input.resume] = nil
    end
    local function receipt()
      local note = Runner.allow_background and STEER_NOTE or ""
      return string.format(MOVED_RECEIPT, prepared.options.name) .. note
    end

    -- pcall so a raised error cannot leak the permit or the session: left to
    -- the garbage collector it keeps the subagent's event relay alive on an
    -- idle VM.
    local foreground_note
    local out, counts = (function()
      ctx:on_background(receipt)
      if Runner.allow_background and input.background == true then
        local moved, move_err = ctx:background()
        if not moved then
          foreground_note = string.format(FOREGROUND_NOTE, tostring(move_err))
        end
      end

      -- Shown only while every slot is taken, moved subagents included.
      resources.permit = Runner.acquire_slot(function()
        card:set_lines(WAIT_FRAME, { head = #WAIT_FRAME })
        ctx:live_buf(card)
      end)
      card:set_lines({})

      -- Only the session's own frames take clicks, never the wait frame.
      if Runner.live then
        card:on("click", function(ev)
          sess:click_view(ev.row)
        end)
        ctx:live_buf(card)
      end
      return Runner.run(sess, prepared, card)
    end)()

    -- Only a failure can be resumed. A stop ends the session, which leaves it no
    -- checkpoint, and the model should not restart work someone stopped on purpose.
    if out.is_error and sid and not ctx:cancelled() then
      local checkpoint = sess:checkpoint()
      if checkpoint then
        local id = sess:id()
        failed[sid] = failed[sid] or {}
        failed[sid][id] = {
          owner = ctx:task_id(),
          checkpoint = checkpoint,
          input = task_input,
          value = prepared.capture and prepared.capture.value,
        }
        -- First, so the reply's last line is one the failure body shows.
        out.llm_output = RESUME_HINT:format(id) .. "\n" .. out.llm_output
      end
    end
    if not out.is_error and task_input.retain == true and sid and not ctx:cancelled() then
      local checkpoint, checkpoint_err = sess:checkpoint_data()
      local workspace, workspace_err
      if checkpoint then
        workspace, workspace_err = maki.agent.workspace_fingerprint(ctx)
      end
      if workspace and workspace ~= starting_workspace then
        workspace, workspace_err = nil, STALE_WORKSPACE
      end
      local saved, save_err
      if workspace and not ctx:cancelled() then
        saved, save_err = Checkpoints.save(sid, {
          id = retained and input.resume or sess:id(),
          owner = ctx:task_id(),
          checkpoint = checkpoint,
          workspace = workspace,
          input = task_input,
        }, function()
          return ctx:cancelled() or (reservation and reservation.cancelled)
        end)
      end
      local id = retained and input.resume or sess:id()
      local note = saved and RETAINED_HINT:format(id, id)
        or RETAIN_FAILED:format(checkpoint_err or workspace_err or save_err or "cancelled")
      out.llm_output = out.llm_output .. "\n\n" .. note
    end
    -- The card stays on the row until the reply's body replaces it: a good run
    -- shows its result, a failed one the card's last frame above why it failed.
    if out.is_error then
      out.body = failure_body(out.llm_output, ctx, card:get_lines())
    else
      out.body = result_body(out.llm_output, ctx, counts)
    end
    if foreground_note then
      out.llm_output = foreground_note .. "\n\n" .. out.llm_output
    end
    return out
  end
  local ok, result = pcall(execute)
  if resources.permit then
    resources.permit:release()
  end
  if resources.sess then
    resources.sess:close(ok and result or { llm_output = tostring(result), is_error = true })
  end
  if not ok then
    error(result, 0)
  end
  return result
end

local function handler(input, ctx)
  local sid = ctx:session_id()
  if not sid or (not input.resume and not input.retain) then
    return run_handler(input, ctx)
  end
  in_flight[sid] = in_flight[sid] or {}
  active_runs[sid] = active_runs[sid] or {}
  local key = input.resume
  if key and in_flight[sid][key] then
    return { llm_output = RESUMING, is_error = true }
  end
  local token = {}
  active_runs[sid][token] = true
  if key then
    in_flight[sid][key] = token
  end
  local function release(cancelled)
    token.cancelled = cancelled
    if active_runs[sid] then
      active_runs[sid][token] = nil
    end
    if key and in_flight[sid] and in_flight[sid][key] == token then
      in_flight[sid][key] = nil
    end
  end
  maki.async.on_cancel(function()
    release(true)
  end)
  local ok, result = pcall(run_handler, input, ctx, token)
  release(token.cancelled)
  if not ok then
    error(result, 0)
  end
  return result
end

local function header(input)
  return input.description or input.resume
end

local function restore(_input, output, is_error, ctx)
  if is_error then
    -- Older builds put the hint last. The failure body leaves it out, so the
    -- host would print the whole reply again below it. With no body, the
    -- host prints it just once. A split, because an unanchored match for the
    -- last line is quadratic in its length and can stall the shared VM.
    local lines = maki.split(output, "\n")
    for i = #lines, 1, -1 do
      if lines[i]:find("%S") then
        if lines[i]:sub(1, #ToolView.RESUME_LEAD) == ToolView.RESUME_LEAD then
          return nil
        end
        break
      end
    end
    return failure_body(output, ctx)
  end
  return result_body(output, ctx)
end

maki.api.register_tool({
  name = "task",
  description = description,
  kind = "execute",
  audiences = { "main", "workflow" },
  examples = examples,
  schema = Runner.schema,
  handler = handler,
  header = header,
  restore = restore,
})
