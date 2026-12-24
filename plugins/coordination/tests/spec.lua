local Board = require("board")
local Store = require("store")
local th = require("maki.test_helpers")

local case = th.case
local eq = th.eq
local has = th.has

local function add(board, task, dependencies, scopes)
  local ok, err = Board.apply(board, {
    action = "add",
    revision = board.revision,
    task = task,
    title = task,
    owner = "manager",
    dependencies = dependencies or {},
    scopes = scopes or {},
    checks = { { id = "test", tool = "bash", command = "cargo test", result = { ok = true, output = "forged" } } },
  })
  assert(ok, err)
end

local function apply(board, input)
  input.revision = board.revision
  local ok, err = Board.apply(board, input)
  assert(ok, err)
end

local function rejected(board, input, expected)
  input.revision = input.revision or board.revision
  local revision = board.revision
  local ok, err = Board.apply(board, input)
  eq(ok, nil)
  has(err, expected)
  eq(board.revision, revision)
end

local function verify(board, task)
  apply(
    board,
    { action = "verify", task = task, owner = "manager", check = "test", tool = "bash", command = "cargo test" }
  )
  return board.running.attempt
end

case("revision_readiness_and_forged_results", function()
  local board = Board.new()
  add(board, "build")
  add(board, "test", { "build" })
  rejected(board, { action = "claim", task = "test", owner = "manager" }, "not ready")
  rejected(board, { action = "claim", task = "build", owner = "other" }, "owner")
  rejected(board, { action = "claim", task = "build", owner = "manager", revision = 0 }, "revision conflict")
  apply(board, { action = "claim", task = "build", owner = "manager" })
  rejected(board, { action = "complete", task = "build", owner = "manager" }, "verification has not passed")
  rejected(
    board,
    { action = "verify", task = "build", owner = "manager", check = "test", tool = "bash", command = "true" },
    "exactly match"
  )
  local attempt = verify(board, "build")
  assert(Board.finish(board, attempt, "failed", "exit 1"))
  rejected(board, { action = "complete", task = "build", owner = "manager" }, "verification has not passed")
  attempt = verify(board, "build")
  assert(Board.finish(board, attempt, "passed", nil))
  apply(board, { action = "complete", task = "build", owner = "manager" })
  eq(Board.view(board).tasks[2].ready, true)
  apply(board, { action = "claim", task = "test", owner = "manager" })
end)

case("dependency_cycles_and_scope_overlap", function()
  local board = Board.new()
  add(board, "a", {}, { "src/agent" })
  add(board, "b", { "a" }, { "src/agent/main.rs" })
  add(board, "c", {}, { "src/agent2" })
  rejected(board, { action = "dependencies", task = "a", dependencies = { "b" } }, "cycle")
  rejected(board, { action = "dependencies", task = "a", dependencies = { "missing" } }, "unknown dependency")
  local view = Board.view(board)
  eq(#view.tasks[1].dependencies, 0)
  eq(#view.tasks[1].overlaps, 1)
  has(view.tasks[1].overlaps[1], "b:")
  eq(#view.tasks[3].overlaps, 0)
end)

case("interruption_fences_late_result", function()
  local board = Board.new()
  add(board, "a")
  apply(board, { action = "claim", task = "a", owner = "manager" })
  local attempt = verify(board, "a")
  rejected(board, { action = "complete", task = "a", owner = "manager" }, "verification in progress")
  apply(board, { action = "recover" })
  local second = verify(board, "a")
  local ok, err = Board.finish(board, attempt, "late", nil)
  eq(ok, nil)
  has(err, "superseded")
  eq(board.running.attempt, second)
  assert(Board.finish(board, second, "new", nil))
  eq(board.tasks[1].checks[1].result.output, "new")
end)

case("run_paths_are_isolated_and_validated", function()
  local a = assert(Store.path("project", "run-a"))
  local b = assert(Store.path("project", "run-b"))
  assert(a ~= b)
  local path, err = Store.path("project", "../escape")
  eq(path, nil)
  has(err, "identifier")
  local board = Board.new()
  rejected(board, {
    action = "add",
    task = "a",
    owner = "manager",
    title = "a",
    scopes = { "../secret" },
    checks = { { id = "x", tool = "bash", command = "true" } },
  }, "invalid")
end)

case("board_roundtrips_with_empty_arrays_and_results", function()
  local board = Board.new()
  add(board, "a")
  local source = assert(maki.json.encode(board))
  has(source, '"dependencies":[]')
  has(source, '"scopes":[]')
  local restored = assert(maki.json.decode(source))
  assert(Board.validate(restored))
  apply(restored, { action = "claim", task = "a", owner = "manager" })
  local attempt = verify(restored, "a")
  assert(Board.finish(restored, attempt, "passed", nil))
  apply(restored, { action = "complete", task = "a", owner = "manager" })
  local again = assert(maki.json.decode(assert(maki.json.encode(restored))))
  assert(Board.validate(again))
  eq(again.tasks[1].checks[1].result.ok, true)
  again.tasks[1].checks[1].result.ok = false
  local valid, err = Board.validate(again)
  eq(valid, nil)
  has(err, "lacks a passing result")
end)

case("store_persists_revision_and_rejects_stale_mutations", function()
  local root = th.mktmpdir("coordination")
  local ok, err = pcall(function()
    local path = assert(Store.path(root, "run"))
    local first = assert(Store.change(path, function(board)
      add(board, "a")
      return true
    end))
    eq(first.revision, 1)
    local restored = assert(Store.read(path))
    eq(restored.tasks[1].id, "a")
    local stale, stale_err = Store.change(path, function(board)
      return Board.apply(board, { action = "claim", revision = 0, task = "a", owner = "manager" })
    end)
    eq(stale, nil)
    has(stale_err, "revision conflict")
    eq(assert(Store.read(path)).revision, 1)
    local results = maki.async.gather({
      function()
        return Store.change(path, function(board)
          return Board.apply(board, { action = "claim", revision = 1, task = "a", owner = "manager" })
        end)
      end,
      function()
        return Store.change(path, function(board)
          return Board.apply(board, { action = "claim", revision = 1, task = "a", owner = "manager" })
        end)
      end,
    })
    local successes = 0
    for _, result in ipairs(results) do
      if result.ok and result.value and result.value.revision == 2 then
        successes = successes + 1
      end
    end
    eq(successes, 1)
    eq(assert(Store.read(path)).revision, 2)
    eq(assert(Store.read(assert(Store.path(root, "other")))).revision, 0)
  end)
  th.rmtree(root)
  assert(ok, err)
end)

th.report()
