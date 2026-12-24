local M = {}

local MAX_ROUNDS = 3
local DEFAULT_TURNS = 12
local MAX_TURNS = 100
local MAX_OBJECTIVE = 4096
local MAX_COMMAND = 4096

local function text(value, limit)
  return type(value) == "string" and #value <= limit and value:match("%S") ~= nil
end

function M.parse(args)
  local turns, budget, rounds
  while true do
    local key, value, rest = args:match("^%-%-([%a]+)%s+(%S+)%s+(.+)$")
    if not key then
      break
    end
    local n = tonumber(value)
    if not n or n <= 0 or n >= math.huge then
      return nil, "Invalid goal limit: " .. value
    end
    if key == "turns" then
      turns = n
    elseif key == "rounds" then
      rounds = n
    elseif key == "usd" then
      budget = n
    else
      return nil, "Unknown goal option: " .. key
    end
    args = rest
  end
  if args:match("^%-%-") then
    return nil, "Usage: /goal [--turns N] [--rounds N] [--usd N] objective"
  end
  local state, err = M.create(args, rounds, turns)
  if state and budget then
    state.budget, state.spent = budget, 0
  end
  return state, err
end

function M.create(objective, rounds, turns)
  if not text(objective, MAX_OBJECTIVE) then
    return nil, "Objective must be nonempty and at most 4096 bytes"
  end
  rounds = rounds or MAX_ROUNDS
  turns = turns or DEFAULT_TURNS
  if type(rounds) ~= "number" or rounds % 1 ~= 0 or rounds < 1 or rounds > MAX_ROUNDS then
    return nil, "Rounds must be an integer from 1 to 3"
  end
  if type(turns) ~= "number" or turns % 1 ~= 0 or turns < 1 or turns > MAX_TURNS then
    return nil, "Turns must be an integer from 1 to 100"
  end
  return {
    version = 1,
    objective = objective,
    status = "active",
    reason = "waiting for initial prompt",
    rounds = 0,
    max_rounds = rounds,
    turns = 0,
    max_turns = turns,
    last_turns = 0,
    awaiting = "initial",
    revision = 1,
  }
end

function M.valid(s)
  return type(s) == "table"
    and s.version == 1
    and text(s.objective, MAX_OBJECTIVE)
    and (s.status == "active" or s.status == "paused" or s.status == "cancelled" or s.status == "completed")
    and type(s.rounds) == "number"
    and s.rounds % 1 == 0
    and s.rounds >= 0
    and type(s.max_rounds) == "number"
    and s.max_rounds % 1 == 0
    and s.max_rounds >= 1
    and s.max_rounds <= MAX_ROUNDS
    and s.rounds <= s.max_rounds
    and type(s.turns) == "number"
    and s.turns % 1 == 0
    and s.turns >= 0
    and type(s.max_turns) == "number"
    and s.max_turns % 1 == 0
    and s.max_turns >= 1
    and s.max_turns <= MAX_TURNS
    and type(s.last_turns) == "number"
    and s.last_turns % 1 == 0
    and s.last_turns >= 0
    and type(s.revision) == "number"
    and s.revision % 1 == 0
    and s.revision >= 1
    and (s.awaiting == nil or s.awaiting == "initial" or s.awaiting == "user")
    and (s.reason == nil or type(s.reason) == "string")
    and (s.pending_complete == nil or s.pending_complete == true)
    and (s.finish_id == nil or type(s.finish_id) == "string")
    and (s.budget == nil or (type(s.budget) == "number" and s.budget > 0 and type(s.spent) == "number" and s.spent >= 0))
    and (s.stop_seen == nil or s.stop_seen == true)
    and (s.verifying == nil or s.verifying == true)
    and (s.running == nil or s.running == true)
    and (s.uncertain == nil or s.uncertain == true)
    and (
      s.verify == nil
      or (
        type(s.verify) == "table"
        and (s.verify.tool == "bash" or s.verify.tool == "pwsh")
        and text(s.verify.command, MAX_COMMAND)
      )
    )
end

function M.pause(s, reason)
  if s.status == "active" then
    s.status, s.reason, s.awaiting, s.pending_complete, s.stop_seen, s.verifying = "paused", reason, nil, nil, nil, nil
    s.revision = s.revision + 1
    return true
  end
  return false
end

function M.resume(s)
  if s.status ~= "paused" then
    return nil, "Goal is not paused"
  end
  if s.rounds >= s.max_rounds or s.turns >= s.max_turns or (s.budget and s.spent >= s.budget) then
    return nil, "Goal budget exhausted; cancel and create a new goal"
  end
  if s.running then
    return nil, "Previous turn has not settled"
  end
  if s.uncertain then
    return nil, "Turn usage is uncertain; cancel and create a new goal"
  end
  s.status, s.reason, s.awaiting, s.last_turns, s.stop_seen, s.running =
    "active", "waiting for user prompt", "user", 0, nil, nil
  s.revision = s.revision + 1
  return true
end

function M.cancel(s)
  if s.status == "cancelled" or s.status == "completed" then
    return nil, "Goal is already finished"
  end
  s.status, s.reason, s.awaiting, s.pending_complete, s.stop_seen, s.verifying =
    "cancelled", "cancelled by user", nil, nil, nil, nil
  s.revision = s.revision + 1
  return true
end

function M.verify(s, tool, command)
  if s.status ~= "paused" then
    return nil, "Pause the goal before changing verification"
  end
  if tool ~= "bash" and tool ~= "pwsh" then
    return nil, "Verification tool must be bash or pwsh"
  end
  if not text(command, MAX_COMMAND) then
    return nil, "Verification command must be nonempty and at most 4096 bytes"
  end
  s.verify = { tool = tool, command = command }
  s.revision = s.revision + 1
  return true
end

function M.user_message(s, msg, initial_prompt)
  if s.status ~= "active" then
    if s.status ~= "paused" or not s.running then
      return false
    end
    s.uncertain = true
    s.revision = s.revision + 1
    return true
  end
  if s.awaiting == "initial" and initial_prompt and msg.text == initial_prompt then
    s.awaiting, s.reason, s.running = nil, "running", true
  elseif s.awaiting == "user" and msg.source ~= "plugin" then
    s.awaiting, s.reason, s.last_turns, s.running = nil, "running", 0, true
  else
    if s.running then
      s.uncertain = true
    end
    return M.pause(s, "interrupted by another message")
  end
  s.revision = s.revision + 1
  return true
end

function M.account(s, turns)
  if type(turns) ~= "number" or turns % 1 ~= 0 or turns < s.last_turns then
    s.uncertain = true
    M.pause(s, "turn accounting unavailable")
    return false
  end
  if turns ~= s.last_turns then
    s.turns = s.turns + turns - s.last_turns
    s.last_turns = turns
    s.revision = s.revision + 1
  end
  return true
end

function M.stop(s, value)
  if s.status ~= "active" or s.awaiting or not s.running then
    return false
  end
  if not M.account(s, value.num_turns) then
    return true
  end
  if s.uncertain then
    return M.pause(s, "turn usage uncertain")
  end
  if s.pending_complete and s.finish_id and s.finish_id ~= value.last_single_tool_id then
    M.invalidate(s)
  end
  if s.verifying then
    M.pause(s, "verification was interrupted")
  end
  if s.status ~= "active" then
    return true
  end
  if value.reason ~= "finished" then
    M.pause(s, "run did not finish normally")
  elseif s.pending_complete then
    s.stop_seen = true
    s.revision = s.revision + 1
  elseif s.turns >= s.max_turns then
    M.pause(s, "turn budget reached")
  elseif s.rounds >= s.max_rounds then
    M.pause(s, "continuation budget reached")
  else
    s.rounds = s.rounds + 1
    s.revision = s.revision + 1
    local nudge = "Continue the user's goal. Check your progress and use goal_finish only when done. "
      .. "If blocked, explain the blocker instead of claiming success. "
      .. "If a verification command was configured, call goal_finish only after your final code changes. Goal: "
      .. s.objective
    value["continue"] = (value["continue"] and value["continue"] .. "\n" or "") .. nudge
  end
  return true
end

function M.end_turn(s, event, turns, cost)
  if s.status == "completed" or s.status == "cancelled" then
    return false
  end
  if s.awaiting then
    M.pause(s, "turn ended before the goal prompt")
    return true
  end
  if s.running and s.budget then
    if cost == nil then
      s.uncertain = true
    else
      s.spent = s.spent + cost
    end
  end
  if s.running and turns == nil then
    s.uncertain = true
  end
  if s.running and turns ~= nil and not M.account(s, turns) then
    s.running = nil
    return true
  end
  s.running = nil
  if s.status ~= "active" then
    s.revision = s.revision + 1
    return true
  end
  if s.uncertain then
    M.pause(s, "turn usage unavailable")
  elseif event == "finished" and s.pending_complete and s.stop_seen then
    s.status, s.reason, s.pending_complete, s.stop_seen =
      "completed", s.verify and "verification passed" or "self-reported completion", nil, nil
    s.revision = s.revision + 1
  else
    M.pause(s, "turn ended: " .. tostring(event))
  end
  return true
end

function M.invalidate(s)
  if s.status ~= "active" or not (s.verifying or s.pending_complete) then
    return false
  end
  s.verifying, s.pending_complete, s.stop_seen = nil, nil, nil
  s.reason = "tool activity after completion request; verify again"
  s.revision = s.revision + 1
  return true
end

function M.begin_finish(s)
  if s.status ~= "active" or s.awaiting or not s.running or s.uncertain or s.pending_complete or s.verifying then
    return nil, "No running goal to finish"
  end
  s.verifying, s.reason = true, "verification in progress"
  s.revision = s.revision + 1
  return true
end

function M.verifier_error(ok, output, err)
  if not ok then
    return tostring(output)
  end
  if err then
    return tostring(err)
  end
  if output == nil then
    return "Verifier returned no result"
  end
  return nil
end

function M.finish(s, revision, passed, tool_id)
  if s.status ~= "active" or s.awaiting or not s.verifying or s.revision ~= revision then
    return nil, "Goal changed while verification was running"
  end
  if not passed then
    M.pause(s, "verification failed")
    return true
  end
  s.finish_id = tool_id
  s.verifying, s.pending_complete, s.stop_seen, s.reason =
    nil, true, nil, "completion requested; waiting for turn to finish"
  s.revision = s.revision + 1
  return true
end

function M.prompt(s)
  return "Work on this explicit goal: "
    .. s.objective
    .. "\nUse tool_search to load goal_finish if needed. Call it alone after your final changes, only when done. Report blockers honestly."
end

function M.status(s)
  if not s then
    return "No goal for this session"
  end
  local verification = s.verify and (s.verify.tool .. ": " .. s.verify.command) or "none (completion is self-reported)"
  local cost = s.budget and (" | $%.4f/$%.4f"):format(s.spent, s.budget) or ""
  return ("Goal %s: %s | %s | continuations %d/%d | turns %d/%d | verification: %s"):format(
    s.status,
    s.objective,
    s.reason or "",
    s.rounds,
    s.max_rounds,
    s.turns,
    s.max_turns,
    verification
  ) .. cost
end

return M
