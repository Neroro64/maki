local Core = require("core")

local FILE = "state.json"
local MAIN_TASK = "main"
local NO_GOAL = "No goal for this session"
local empty = {}
local blocked = {}
local initializing = {}
local generation = {}

local function interrupt(session)
  generation[session] = (generation[session] or 0) + 1
end

local function path(session): (string?, string?)
  local dir, err = maki.session.data_dir({ session = session })
  if not dir then
    return nil, err
  end
  return maki.fs.joinpath(dir, FILE), nil
end

local function read_state(file)
  local meta, err = maki.fs.metadata(file)
  if err or not meta then
    return nil, err
  end
  local content
  content, err = maki.fs.read(file)
  if not content then
    return nil, err
  end
  local state
  state, err = maki.json.decode(content)
  if err or not Core.valid(state) then
    return nil, "Invalid goal state: " .. tostring(err or "invalid fields")
  end
  return state
end

local function save_state(file, state)
  local encoded, err = maki.json.encode(state)
  if not encoded then
    return nil, err
  end
  local ok
  ok, err = maki.fs.mkdir(maki.fs.dirname(file), { parents = true })
  if not ok then
    return nil, err
  end
  return maki.fs.atomic_write(file, encoded)
end

local function with_state(session, fn)
  local file, err = path(session)
  if not file then
    return nil, err
  end
  local lock
  lock, err = maki.fs.write_lock(file)
  if not lock then
    return nil, err
  end
  local ok, result, failure = pcall(function()
    local state, load_err = read_state(file)
    if load_err then
      return nil, load_err
    end
    local next_state, answer, update_err = fn(state)
    if update_err then
      return nil, update_err
    end
    if next_state then
      local saved, save_err = save_state(file, next_state)
      if not saved then
        return nil, save_err
      end
      empty[session] = nil
    else
      empty[session] = state == nil
    end
    return answer, nil
  end)
  lock:release()
  if not ok then
    return nil, tostring(result)
  end
  return result, failure
end

local function change(session, fn)
  return with_state(session, function(state)
    if not state then
      return nil, nil, NO_GOAL
    end
    local ok, err = fn(state)
    if not ok then
      return nil, nil, err
    end
    return state, Core.status(state)
  end)
end

local function status(session)
  return with_state(session, function(state)
    return nil, Core.status(state)
  end)
end

local function idle(session)
  local snapshot, err = maki.session.read({ session = session })
  if not snapshot then
    return nil, err
  end
  if snapshot.status ~= "idle" or not snapshot.queue or snapshot.queue.count ~= 0 then
    return nil, "Goal requires an idle session with an empty visible queue"
  end
  return true
end

local function start(session, objective)
  local ok, err = idle(session)
  if not ok then
    return nil, err
  end
  local created
  created, err = Core.parse(objective)
  if not created then
    return nil, err
  end
  local prompt = Core.prompt(created)
  local saved
  saved, err = with_state(session, function(state)
    if state and (state.status == "active" or state.status == "paused") then
      return nil, nil, "Cancel the existing goal first"
    end
    return created, true
  end)
  if not saved then
    return nil, err
  end
  initializing[session] = prompt
  blocked[session] = nil
  local result
  result, err = maki.session.prompt(prompt, { session = session })
  if result ~= "started" then
    initializing[session] = nil
    local _, pause_err = change(session, function(state)
      return Core.pause(state, result == "queued" and "initial prompt was queued" or "initial prompt failed")
    end)
    if pause_err then
      blocked[session] = true
    end
    return nil, (err or "Initial prompt was queued; the goal is paused") .. (pause_err and "; " .. pause_err or "")
  end
  return Core.status(created)
end

local function command(session, args)
  args = (args or ""):match("^%s*(.-)%s*$")
  if args == "" or args == "status" then
    return status(session)
  end
  if args == "pause" then
    interrupt(session)
    local result, err = change(session, function(state)
      if not Core.pause(state, "paused by user") then
        return nil, "Goal is not active"
      end
      return true
    end)
    if result then
      blocked[session] = nil
    end
    return result, err
  end
  if args == "resume" then
    local ok, err = idle(session)
    if not ok then
      return nil, err
    end
    local result
    result, err = change(session, function(state)
      if state.running then
        Core.end_turn(state, "recovered after idle", nil)
      end
      return Core.resume(state)
    end)
    if result then
      blocked[session] = nil
      result = result .. " | Send a new message to continue; resume does not start a turn"
    end
    return result, err
  end
  if args == "cancel" then
    interrupt(session)
    local result, err = change(session, Core.cancel)
    if result then
      blocked[session] = nil
    end
    return result, err
  end
  local tool, verification = args:match("^verify%s+(%S+)%s+(.+)$")
  if tool then
    return change(session, function(state)
      return Core.verify(state, tool, verification)
    end)
  end
  return start(session, args)
end

maki.api.register_command({
  name = "/goal",
  description = "Start or inspect a bounded goal; pause, resume, cancel, or set verification",
  nargs = "*",
  handler = function(opts)
    local session, err = maki.session.current()
    if not session then
      return maki.ui.flash("Goal: " .. tostring(err))
    end
    local result
    result, err = command(session, opts.args)
    maki.ui.flash(result or ("Goal: " .. tostring(err)))
  end,
})

maki.api.set_slot("agent.user_message", function(prev, msg, ctx)
  if ctx.session_id and not ctx.task_id and not empty[ctx.session_id] then
    interrupt(ctx.session_id)
    local _, err = with_state(ctx.session_id, function(state)
      if not state then
        return nil, true
      end
      local expected = initializing[ctx.session_id]
      if state.awaiting == "initial" and not expected then
        Core.pause(state, "initial prompt is no longer authorized")
        return state, true
      end
      if not Core.user_message(state, msg, expected) then
        return nil, true
      end
      if state.status == "active" and state.running then
        msg.max_turns = state.max_turns - state.turns
        if state.budget then
          msg.max_budget_usd = state.budget - state.spent
        end
      end
      initializing[ctx.session_id] = nil
      return state, true
    end)
    if err then
      blocked[ctx.session_id] = true
      maki.notify("Goal state error: " .. tostring(err), "warn")
    end
  end
  return prev(msg, ctx)
end)

maki.api.set_slot("agent.stop", function(prev, value, ctx)
  if not ctx.session_id or ctx.task_id or empty[ctx.session_id] then
    return prev(value, ctx)
  end
  if blocked[ctx.session_id] then
    return nil, "Goal state needs user attention"
  end
  local current_generation = generation[ctx.session_id]
  local snapshot, snapshot_err = maki.session.read({ session = ctx.session_id })
  local proposed = {}
  for key, item in pairs(value) do
    proposed[key] = item
  end
  local _, err = with_state(ctx.session_id, function(state)
    if not state or state.status ~= "active" then
      return nil, true
    end
    if state.awaiting then
      Core.pause(state, "expected user prompt was not delivered")
      return state, true
    end
    if not snapshot or not snapshot.queue or snapshot.queue.count ~= 0 then
      Core.pause(state, snapshot_err and "session status unavailable" or "queued or unknown user input")
      return state, true
    end
    if not Core.stop(state, proposed) then
      return nil, true
    end
    return state, true
  end)
  if err then
    blocked[ctx.session_id] = true
    return nil, "Goal state error: " .. tostring(err)
  end
  if blocked[ctx.session_id] then
    return nil, "Goal state needs user attention"
  end
  local latest = maki.session.read({ session = ctx.session_id })
  if current_generation ~= generation[ctx.session_id] or not latest or not latest.queue or latest.queue.count ~= 0 then
    local _, pause_err = with_state(ctx.session_id, function(state)
      if not state or not Core.pause(state, "queued or changed user input") then
        return nil, true
      end
      return state, true
    end)
    if pause_err then
      return nil, "Goal state error: " .. tostring(pause_err)
    end
    return prev(value, ctx)
  end
  return prev(proposed, ctx)
end)

local function pause_on_end(ev)
  local session = ev.data.session_id
  if not session or empty[session] then
    return
  end
  local _, err = with_state(session, function(state)
    if
      not state
      or (not state.running and not state.awaiting)
      or state.status == "completed"
      or state.status == "cancelled"
    then
      return nil, true
    end
    Core.end_turn(state, ev.event == "TurnError" and "error" or ev.data.reason, ev.data.num_turns, ev.data.cost)
    return state, true
  end)
  if err then
    blocked[session] = true
    maki.notify("Goal state error: " .. tostring(err), "warn")
  end
end

maki.api.create_autocmd({ "TurnEnd", "TurnError" }, { callback = pause_on_end })
maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    local session = ev.data.session_id
    if session and not empty[session] then
      local _, err = with_state(session, function(state)
        if not state or not Core.pause(state, "session ended") then
          return nil, true
        end
        return state, true
      end)
      if err then
        maki.notify("Goal state error: " .. tostring(err), "warn")
      end
    end
    if session then
      blocked[session], empty[session], initializing[session], generation[session] = nil, nil, nil, nil
    end
  end,
})

maki.api.register_tool({
  name = "goal_finish",
  description = "Finish the current explicitly started goal after completing its objective. Runs only a verifier explicitly configured by the user, through normal tool permissions.",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local session = ctx:session_id()
    if not session or ctx:task_id() ~= MAIN_TASK then
      return { llm_output = "Only the parent session can finish its goal", is_error = true }
    end
    local snapshot, err = maki.session.read({ session = session })
    if not snapshot or not snapshot.queue or snapshot.queue.count ~= 0 then
      return {
        llm_output = "Goal completion requires an empty visible input queue: "
          .. tostring(err or "unknown or queued input"),
        is_error = true,
      }
    end
    local tool_id = ctx:tool_use_id()
    if not tool_id then
      return { llm_output = "Call goal_finish directly, alone in a tool round", is_error = true }
    end
    local state
    state, err = with_state(session, function(current)
      if not current then
        return nil, nil, NO_GOAL
      end
      local ok, begin_err = Core.begin_finish(current)
      if not ok then
        return nil, nil, begin_err
      end
      return current, current
    end)
    if not state then
      return { llm_output = tostring(err), is_error = true }
    end
    local revision, verify_err = state.revision, nil
    if state.verify then
      local ok, output, call_err =
        pcall(maki.agent.call_tool, ctx, state.verify.tool, { command = state.verify.command })
      verify_err = Core.verifier_error(ok, output, call_err)
    end
    local result
    result, err = change(session, function(current)
      return Core.finish(current, revision, verify_err == nil, tool_id)
    end)
    if not result then
      return { llm_output = tostring(err), is_error = true }
    end
    if verify_err then
      return { llm_output = "Goal verification failed: " .. tostring(verify_err), is_error = true }
    end
    return result
  end,
})
