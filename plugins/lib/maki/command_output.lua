local output_limits = require("maki.output_limits")

local M = {}

local FULL_OUTPUT_REF = 'Full output: %s (use output_search with ref="%s")'

function M.format_ref(id)
  return FULL_OUTPUT_REF:format(id, id)
end

function M.total_lines(count)
  return "Total output lines: " .. count
end

local function count_lines(text)
  local count = (text == "" or text:sub(-1) == "\n") and 0 or 1
  for _ in text:gmatch("\n") do
    count = count + 1
  end
  return count
end

local function retain(text, store_opts)
  if store_opts and store_opts.session then
    local stored, err = maki.output.store({
      session = store_opts.session,
      tool = store_opts.tool,
      call_id = store_opts.call_id,
      text = text,
    })
    if stored then
      return M.format_ref(stored.id)
    end
    return nil, err
  end
  local path, err = maki.fn.retain_output(text)
  if path then
    return "Full output: " .. path
  end
  return nil, err
end

--- Keep the original capture whenever presentation hides output. Interrupted
--- commands also retain their partial capture, even when it fits on screen.
function M.render(text, max_lines, max_bytes, tail, interrupted, store_opts)
  local output = tail and output_limits.tail(text, tail) or text
  output = output_limits.cut_middle(output, max_lines, max_bytes)
  local reduced = output ~= text
  if reduced or (interrupted and text ~= "") then
    local line, err = retain(text, store_opts)
    if line then
      if reduced then
        line = M.total_lines(count_lines(text)) .. "\n" .. line
      end
      output = output .. (output ~= "" and "\n" or "") .. line
    else
      output = text .. (text ~= "" and "\n" or "") .. "[output retention failed: " .. tostring(err) .. "; showing full capture]"
    end
  end
  return output, reduced
end

function M.exited(output, code, reduced)
  if code ~= 0 or reduced or output == "" then
    return output .. (output ~= "" and "\n" or "") .. "Exit code: " .. code
  end
  return output
end

return M
