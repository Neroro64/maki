local Board = require("board")

local M = {}
local MAX_BOARD_BYTES = 1024 * 1024

function M.path(root: string, run: string)
  if type(run) ~= "string" or #run == 0 or #run > 80 or not run:match("^[%w_%-]+$") then
    return nil, "run must be an alphanumeric, hyphen or underscore identifier"
  end
  return maki.fs.joinpath(root, ".maki", "orchestrate", run, "board.json")
end

function M.read(path)
  local meta, err = maki.fs.metadata(path)
  if err then
    return nil, err
  end
  if not meta then
    return Board.new()
  end
  if not meta.is_file or meta.size > MAX_BOARD_BYTES then
    return nil, "invalid board file or size budget exceeded"
  end
  local source
  source, err = maki.fs.read(path)
  if not source then
    return nil, err
  end
  local board
  board, err = maki.json.decode(source)
  if not board then
    return nil, "invalid board JSON: " .. tostring(err)
  end
  local valid
  valid, err = Board.validate(board)
  if not valid then
    return nil, "invalid board: " .. tostring(err)
  end
  return board
end

function M.change(path, callback, register_cancel)
  local permit, err = maki.fs.write_lock(path)
  if not permit then
    return nil, err
  end
  if register_cancel then
    register_cancel(function()
      permit:release()
    end)
  end
  local ok, result, detail = pcall(function()
    local board, read_err = M.read(path)
    if not board then
      return nil, read_err
    end
    local applied, apply_err = callback(board)
    if not applied then
      return nil, apply_err
    end
    local source, encode_err = maki.json.encode(board)
    if not source then
      return nil, encode_err
    end
    if #source > MAX_BOARD_BYTES then
      return nil, "board size budget exceeded"
    end
    local made, mkdir_err = maki.fs.mkdir(maki.fs.dirname(path), { parents = true })
    if not made then
      return nil, mkdir_err
    end
    local written, write_err = maki.fs.atomic_write(path, source)
    if not written then
      return nil, write_err
    end
    return board
  end)
  permit:release()
  if not ok then
    return nil, tostring(result)
  end
  return result, detail
end

return M
