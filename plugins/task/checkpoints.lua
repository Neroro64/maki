local Checkpoints = {}

local MAX_RETAINED = 8
local MAX_CHECKPOINT_BYTES = 4 * 1024 * 1024
local FILE_NAME = "workers.json"
local VERSION = 1

local function valid(data)
  if type(data) ~= "table" or data.version ~= VERSION or type(data.entries) ~= "table" then
    return false
  end
  if #data.entries > MAX_RETAINED then
    return false
  end
  for _, entry in ipairs(data.entries) do
    if
      type(entry) ~= "table"
      or type(entry.id) ~= "string"
      or type(entry.owner) ~= "string"
      or type(entry.workspace) ~= "string"
      or type(entry.checkpoint) ~= "string"
      or type(entry.input) ~= "table"
    then
      return false
    end
  end
  return true
end

function Checkpoints.empty()
  return { version = VERSION, entries = {} }
end

function Checkpoints.get(data, id, owner)
  for _, entry in ipairs(data.entries) do
    if entry.id == id and entry.owner == owner then
      return entry
    end
  end
end

function Checkpoints.check(data, id, owner, workspace)
  local entry = Checkpoints.get(data, id, owner)
  if not entry then
    return nil, "missing"
  end
  if entry.workspace ~= workspace then
    return nil, "stale"
  end
  return entry
end

function Checkpoints.put(data, entry)
  for i = #data.entries, 1, -1 do
    if data.entries[i].id == entry.id then
      table.remove(data.entries, i)
    end
  end
  table.insert(data.entries, entry)
  while #data.entries > MAX_RETAINED do
    table.remove(data.entries, 1)
  end
end

local function path(sid): (string?, string?, string?)
  local dir, err = maki.session.data_dir({ session = sid })
  if not dir then
    return nil, err, nil
  end
  return maki.fs.joinpath(dir, FILE_NAME), nil, dir
end

function Checkpoints.load(sid)
  local file, err = path(sid)
  if not file then
    return nil, err
  end
  local meta, meta_err = maki.fs.metadata(file)
  if meta_err then
    return nil, meta_err
  end
  if not meta then
    return Checkpoints.empty()
  end
  if not meta.is_file or meta.size > MAX_CHECKPOINT_BYTES then
    return nil, "retained worker data exceeds size limit"
  end
  local raw, read_err = maki.fs.read(file)
  if not raw then
    return nil, read_err
  end
  local data, decode_err = maki.json.decode(raw)
  if decode_err or not valid(data) then
    return nil, "invalid retained worker data"
  end
  return data
end

function Checkpoints.save(sid, entry, cancelled)
  local file, err, dir = path(sid)
  if not file or not dir then
    return nil, err
  end
  local lock, lock_err = maki.fs.write_lock(file)
  if not lock then
    return nil, lock_err
  end
  local ok, saved, save_err = pcall(function()
    local data, load_err = Checkpoints.load(sid)
    if not data then
      return nil, load_err
    end
    Checkpoints.put(data, entry)
    local raw, encode_err = maki.json.encode(data)
    if not raw then
      return nil, encode_err
    end
    if #raw > MAX_CHECKPOINT_BYTES then
      return nil, "retained worker data exceeds size limit"
    end
    local made, mkdir_err = maki.fs.mkdir(dir, { parents = true })
    if not made then
      return nil, mkdir_err
    end
    if cancelled() then
      return nil, "cancelled"
    end
    return maki.fs.atomic_write(file, raw)
  end)
  lock:release()
  if not ok then
    error(saved, 0)
  end
  return saved, save_err
end

return Checkpoints
