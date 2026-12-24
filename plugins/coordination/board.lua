local truncate = require("maki.truncate")

local M = {}

local MAX_TASKS = 64
local MAX_ITEMS = 16
local MAX_WARNINGS = 32
local MAX_TEXT = 2048
local MAX_OUTPUT = 4096

local function array()
  return maki.json.decode("[]")
end

local function copy_array(value)
  local result = array()
  for _, item in ipairs(value) do
    result[#result + 1] = item
  end
  return result
end

local function text(value)
  return type(value) == "string" and #value > 0 and #value <= MAX_TEXT and not value:match("^%s*$")
end

local function id(value)
  return text(value) and #value <= 80 and value:match("^[%w_%-]+$") ~= nil
end

local function list(value)
  return value == nil and array() or value
end

local function strings(value, validate)
  if type(value) ~= "table" or #value > MAX_ITEMS then
    return false
  end
  local seen, count = {}, 0
  for key, item in pairs(value) do
    if type(key) ~= "number" or key < 1 or key % 1 ~= 0 or not validate(item) or seen[item] then
      return false
    end
    seen[item] = true
    count = count + 1
  end
  return count == #value
end

local function scope(value)
  if not text(value) then
    return false
  end
  local normalized = value:gsub("\\", "/")
  if
    normalized:sub(1, 1) == "/"
    or normalized:find(":", 1, true)
    or normalized:find("*", 1, true)
    or normalized:find("?", 1, true)
    or normalized:find("//", 1, true)
  then
    return false
  end
  for part in normalized:gmatch("[^/]+") do
    if part == "." or part == ".." then
      return false
    end
  end
  return true
end

local function find(board, task_id)
  for _, task in ipairs(board.tasks) do
    if task.id == task_id then
      return task
    end
  end
end

local function cycle(board, start, visiting, visited)
  if visiting[start] then
    return true
  end
  if visited[start] then
    return false
  end
  visiting[start] = true
  local task = find(board, start)
  if task then
    for _, dep in ipairs(task.dependencies) do
      if cycle(board, dep, visiting, visited) then
        return true
      end
    end
  end
  visiting[start], visited[start] = nil, true
  return false
end

local function ready(board, task)
  for _, dep in ipairs(task.dependencies) do
    local prerequisite = find(board, dep)
    if not prerequisite or prerequisite.status ~= "completed" then
      return false
    end
  end
  return true
end

local function overlaps(a, b)
  a = a:gsub("\\", "/"):gsub("/+$", ""):lower()
  b = b:gsub("\\", "/"):gsub("/+$", ""):lower()
  return a == b or a:sub(1, #b + 1) == b .. "/" or b:sub(1, #a + 1) == a .. "/"
end

local function checks_valid(checks)
  if type(checks) ~= "table" or #checks == 0 or #checks > MAX_ITEMS then
    return false
  end
  local seen, count = {}, 0
  for key, check in pairs(checks) do
    if
      type(key) ~= "number"
      or key < 1
      or key % 1 ~= 0
      or type(check) ~= "table"
      or not id(check.id)
      or seen[check.id]
      or (check.tool ~= "bash" and check.tool ~= "pwsh")
      or not text(check.command)
    then
      return false
    end
    seen[check.id] = true
    count = count + 1
  end
  return count == #checks
end

function M.new()
  return { version = 1, revision = 0, tasks = array() }
end

function M.validate(board)
  if
    type(board) ~= "table"
    or board.version ~= 1
    or type(board.revision) ~= "number"
    or board.revision < 0
    or board.revision % 1 ~= 0
    or type(board.tasks) ~= "table"
    or #board.tasks > MAX_TASKS
  then
    return nil, "invalid board header"
  end
  local seen, count = {}, 0
  for key, task in pairs(board.tasks) do
    if
      type(key) ~= "number"
      or key < 1
      or key % 1 ~= 0
      or type(task) ~= "table"
      or not id(task.id)
      or seen[task.id]
      or not text(task.title)
      or not text(task.owner)
      or not strings(task.dependencies, id)
      or not strings(task.scopes, scope)
      or not checks_valid(task.checks)
      or (task.status ~= "pending" and task.status ~= "in_progress" and task.status ~= "completed")
    then
      return nil, "invalid stored task"
    end
    for _, check in ipairs(task.checks) do
      if
        check.result ~= nil
        and (
          type(check.result) ~= "table"
          or type(check.result.ok) ~= "boolean"
          or type(check.result.output) ~= "string"
        )
      then
        return nil, "invalid stored check result"
      end
    end
    seen[task.id] = true
    count = count + 1
  end
  if count ~= #board.tasks then
    return nil, "invalid task array"
  end
  for _, task in ipairs(board.tasks) do
    for _, dep in ipairs(task.dependencies) do
      if not seen[dep] then
        return nil, "missing stored dependency"
      end
    end
    if cycle(board, task.id, {}, {}) then
      return nil, "stored dependency cycle"
    end
    if task.status ~= "pending" and not ready(board, task) then
      return nil, "active task has incomplete dependency"
    end
    if task.status == "completed" then
      for _, check in ipairs(task.checks) do
        if not check.result or not check.result.ok then
          return nil, "completed task lacks a passing result"
        end
      end
    end
  end
  if board.running ~= nil then
    local running = board.running
    if
      type(running) ~= "table"
      or not id(running.task)
      or not id(running.check)
      or type(running.attempt) ~= "number"
      or running.attempt % 1 ~= 0
      or running.attempt < 1
      or running.attempt > board.revision
      or not seen[running.task]
    then
      return nil, "invalid running check"
    end
    local task = find(board, running.task)
    local found = false
    for _, check in ipairs(task.checks) do
      if check.id == running.check and check.result == nil then
        found = true
      end
    end
    if not found or task.status ~= "in_progress" then
      return nil, "invalid running check"
    end
  end
  return true
end

function M.view(board)
  local result = { version = board.version, revision = board.revision, running = board.running, tasks = array() }
  for _, task in ipairs(board.tasks) do
    local warnings = array()
    for _, other in ipairs(board.tasks) do
      if #warnings >= MAX_WARNINGS then
        break
      end
      if task.id ~= other.id and other.status ~= "completed" and task.status ~= "completed" then
        local found = false
        for _, left in ipairs(task.scopes) do
          for _, right in ipairs(other.scopes) do
            if overlaps(left, right) then
              warnings[#warnings + 1] = other.id .. ": " .. left .. " <> " .. right
              found = true
              break
            end
          end
          if found then
            break
          end
        end
      end
    end
    result.tasks[#result.tasks + 1] = {
      id = task.id,
      title = task.title,
      owner = task.owner,
      status = task.status,
      ready = task.status == "pending" and ready(board, task),
      dependencies = task.dependencies,
      scopes = task.scopes,
      overlaps = warnings,
      checks = task.checks,
    }
  end
  return result
end

function M.apply(board, input)
  if input.revision ~= board.revision then
    return nil, "revision conflict; read the board and retry"
  end
  if board.running and input.action ~= "recover" then
    return nil, "verification in progress; wait or explicitly recover"
  end
  if input.action == "recover" then
    if not board.running then
      return nil, "no interrupted verification to recover"
    end
    board.running = nil
  elseif input.action == "add" then
    if #board.tasks >= MAX_TASKS then
      return nil, "task budget exceeded"
    end
    if not id(input.task) or find(board, input.task) then
      return nil, "invalid or duplicate task id"
    end
    if not text(input.title) or not text(input.owner) then
      return nil, "title and owner are required"
    end
    local dependencies, scopes, checks = list(input.dependencies), list(input.scopes), input.checks
    if not strings(dependencies, id) or not strings(scopes, scope) or not checks_valid(checks) then
      return nil, "invalid dependencies, scopes, or verification checks"
    end
    for _, dep in ipairs(dependencies) do
      if not find(board, dep) then
        return nil, "unknown dependency: " .. dep
      end
    end
    local clean = array()
    for _, check in ipairs(checks) do
      clean[#clean + 1] = { id = check.id, tool = check.tool, command = check.command }
    end
    board.tasks[#board.tasks + 1] = {
      id = input.task,
      title = input.title,
      owner = input.owner,
      status = "pending",
      dependencies = copy_array(dependencies),
      scopes = copy_array(scopes),
      checks = clean,
    }
  elseif input.action == "dependencies" then
    local task = find(board, input.task)
    if not task or task.status ~= "pending" then
      return nil, "task must be pending"
    end
    local dependencies = input.dependencies
    if not strings(dependencies, id) then
      return nil, "invalid dependencies"
    end
    for _, dep in ipairs(dependencies) do
      if not find(board, dep) then
        return nil, "unknown dependency: " .. dep
      end
    end
    local old = task.dependencies
    task.dependencies = copy_array(dependencies)
    if cycle(board, task.id, {}, {}) then
      task.dependencies = old
      return nil, "dependency cycle"
    end
  elseif input.action == "claim" or input.action == "complete" then
    local task = find(board, input.task)
    if not task then
      return nil, "unknown task"
    end
    if input.owner ~= task.owner then
      return nil, "owner does not match"
    end
    if input.action == "claim" then
      if task.status ~= "pending" or not ready(board, task) then
        return nil, "task is not ready to claim"
      end
      task.status = "in_progress"
    else
      if task.status ~= "in_progress" or not ready(board, task) then
        return nil, "task is not in progress or dependencies are incomplete"
      end
      for _, check in ipairs(task.checks) do
        if not check.result or not check.result.ok then
          return nil, "verification has not passed: " .. check.id
        end
      end
      task.status = "completed"
    end
  elseif input.action == "verify" then
    local task = find(board, input.task)
    if not task or task.status ~= "in_progress" or input.owner ~= task.owner then
      return nil, "verification requires the in-progress task owner"
    end
    local selected
    for _, check in ipairs(task.checks) do
      if check.id == input.check then
        selected = check
        break
      end
    end
    if not selected or input.tool ~= selected.tool or input.command ~= selected.command then
      return nil, "verification tool and command must exactly match the declared check"
    end
    selected.result = nil
    board.running = { task = task.id, check = selected.id, attempt = board.revision + 1 }
  else
    return nil, "unknown action"
  end
  board.revision = board.revision + 1
  return true
end

function M.finish(board, attempt, output, err)
  local running = board.running
  if not running or running.attempt ~= attempt then
    return nil, "verification was recovered or superseded; result discarded"
  end
  local task = find(board, running.task)
  for _, check in ipairs(task.checks) do
    if check.id == running.check then
      local value = tostring(err or output or "")
      check.result = { ok = err == nil, output = truncate(value, nil, MAX_OUTPUT), truncated = #value > MAX_OUTPUT }
      board.running = nil
      board.revision = board.revision + 1
      return true
    end
  end
  return nil, "running check is missing"
end

return M
