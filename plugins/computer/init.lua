local ToolView = require("maki.tool_view")

local BATCH_MIN_STEPS = 1
local BATCH_MAX_STEPS = 32

local opts = maki.api.register_options({
  confirm_input = {
    default = false,
    desc = "Ask again before mouse, keyboard and clipboard actions even with matching allow rules. The allow default and yolo mode still apply.",
  },
})

local ACTIONS = {
  screenshot = true,
  mouse = true,
  keyboard = true,
  position = true,
  display = true,
  clipboard = true,
  batch = true,
}

local BATCH_STEP_ACTIONS = {
  mouse = true,
  keyboard = true,
  screenshot = true,
}

local function summarize(input)
  if input.action == "mouse" then
    if input.mouse_action == "drag" then
      return "mouse drag " .. (type(input.points) == "table" and #input.points or 0) .. " points"
    end
    local target = input.x and input.y and string.format(" at %d,%d", input.x, input.y) or ""
    return "mouse " .. (input.mouse_action or "") .. target
  elseif input.action == "keyboard" then
    if input.text then
      return "type text"
    end
    return "key " .. (input.key or "")
  elseif input.action == "clipboard" then
    if input.text then
      return "clipboard set text"
    end
    if input.image_path then
      return "clipboard set image " .. input.image_path
    end
    return "clipboard get" .. (input.path and " image → " .. input.path or "")
  elseif input.action == "batch" then
    return "batch " .. (type(input.actions) == "table" and #input.actions or 0) .. " steps"
  else
    return input.action
  end
end

local function create_computer_view(input)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, { max_lines = 5, keep = "tail" })
  view:set_header({ { summarize(input) } })
  buf:on("click", function()
    view:toggle()
  end)
  return buf, view
end

local description = [[Control the desktop: mouse, keyboard, screenshots, clipboard.

Actions:
- screenshot: save the desktop PNG. Set preview=true to see it in the same call. Scale preview coordinates to the reported width/height, then add the origin.
- mouse: mouse_action=move|click|press|release|scroll|drag. Except for drag, supply both x,y to target an absolute position, or omit both to use the pointer (except move).
- drag: pass 2 to 128 absolute points=[{x,y},...] instead of x,y. Press at the first point, move through the rest, then release. Use drag strokes for drawing.
- keyboard: text to type, or key as a name/combo (enter, escape, tab, up, ctrl+c, cmd+v on macOS, ctrl+v elsewhere, f1).
- position: report the mouse pointer position.
- display: report the screen size.
- clipboard: get text (default), get image with path, set text, or set image from image_path.
- batch: actions=[step,...] with 1 to 32 steps of mouse, keyboard or screenshot, run in order. Only the last step may be a screenshot. Stops at the first failing step.

Needs an interactive desktop. Screenshots use native macOS capture of the main screen, Windows capture, X11, Wayland wlr-screencopy, or the Unix desktop portal. macOS needs Screen Recording and Accessibility permission for the terminal or maki. On Wayland, input uses the RemoteDesktop portal or, when the compositor exposes them, virtual-pointer and virtual-keyboard protocols; share all monitors when prompted. Global pointer position is unavailable. Calls fail cleanly when no backend is available. Screenshot before acting blind, and after acting to verify.
]]

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- computer: screenshot first to see the screen, act, screenshot again to verify. Keyboard keys are names like enter/ctrl+c, not raw codes. To draw, use mouse drag strokes instead of generating an image and pasting it. Chain related mouse and keyboard steps with action=batch.",
})

local function is_sensitive(action)
  return action == "mouse" or action == "keyboard" or action == "clipboard"
end

local function validate_batch(steps)
  if type(steps) ~= "table" or #steps < BATCH_MIN_STEPS or #steps > BATCH_MAX_STEPS then
    return "actions must be a list of " .. BATCH_MIN_STEPS .. " to " .. BATCH_MAX_STEPS .. " steps"
  end
  for i = 1, #steps do
    local step = steps[i]
    if type(step) ~= "table" or not BATCH_STEP_ACTIONS[step.action] then
      return "step " .. i .. " action must be mouse, keyboard or screenshot"
    end
    if step.action == "screenshot" and i ~= #steps then
      return "step " .. i .. " is a screenshot but only the last step may be one"
    end
    if step.action == "mouse" and not step.mouse_action then
      return "step " .. i .. " mouse needs mouse_action"
    end
    if step.action == "keyboard" and not (step.text or step.key) then
      return "step " .. i .. " keyboard needs text or key"
    end
  end
  return nil
end

local function run_step(input)
  local action = input.action

  if action == "screenshot" then
    local r, err = maki.computer.screenshot({ path = input.path, preview = input.preview })
    if not r then
      return { llm_output = "error: " .. err, is_error = true }
    end
    local caption = string.format("saved %s (%dx%d, origin %d,%d)", r.path, r.width, r.height, r.x, r.y)
    if r.image then
      caption = caption .. string.format(", preview %dx%d", r.image:width(), r.image:height())
    end
    return { llm_output = caption, image = r.image }
  elseif action == "mouse" then
    local r, err = maki.computer.mouse({
      action = input.mouse_action,
      x = input.x,
      y = input.y,
      points = input.points,
      button = input.button,
      amount = input.amount,
      axis = input.axis,
    })
    if not r then
      return { llm_output = "error: " .. err, is_error = true }
    end
    return { llm_output = "ok" }
  elseif action == "keyboard" then
    local r, err = maki.computer.keyboard({ text = input.text, key = input.key })
    if not r then
      return { llm_output = "error: " .. err, is_error = true }
    end
    return { llm_output = "ok" }
  elseif action == "position" then
    local r, err = maki.computer.position({})
    if not r then
      return { llm_output = "error: " .. err, is_error = true }
    end
    return { llm_output = r.x .. "," .. r.y }
  elseif action == "display" then
    local r, err = maki.computer.display({})
    if not r then
      return { llm_output = "error: " .. err, is_error = true }
    end
    return { llm_output = r.width .. "x" .. r.height }
  else
    local r, err = maki.computer.clipboard({
      text = input.text,
      image_path = input.image_path,
      path = input.path,
      get = input.get,
    })
    if not r then
      return { llm_output = "error: " .. err, is_error = true }
    end
    if r.set then
      return { llm_output = "clipboard set" }
    end
    if r.path then
      return { llm_output = "saved " .. r.path .. " (" .. r.width .. "x" .. r.height .. ")" }
    end
    return { llm_output = r.text or "" }
  end
end

local function run_batch(steps)
  local problem = validate_batch(steps)
  if problem then
    return { llm_output = "error: batch: " .. problem, is_error = true }
  end
  local result
  for i, step in ipairs(steps) do
    result = run_step(step)
    if result.is_error then
      local reason = (result.llm_output:gsub("^error: ", ""))
      return { llm_output = "error: batch step " .. i .. ": " .. reason, is_error = true }
    end
  end
  if steps[#steps].action == "screenshot" then
    return result
  end
  return { llm_output = "ok (" .. #steps .. " steps)" }
end

maki.api.register_tool({
  name = "computer",
  kind = "execute",
  description = description,
  schema = {
    type = "object",
    properties = {
      action = {
        type = "string",
        description = "One of: screenshot, mouse, keyboard, position, display, clipboard, batch",
        required = true,
      },
      path = { type = "string", description = "File to write the screenshot to (default: maki state dir)" },
      preview = { type = "boolean", description = "screenshot: attach a scaled image to the result (default false)" },
      mouse_action = { type = "string", description = "mouse: move | click | press | release | scroll | drag" },
      x = { type = "integer", description = "mouse: absolute desktop x" },
      y = { type = "integer", description = "mouse: absolute desktop y" },
      points = {
        type = "array",
        description = "mouse drag: absolute desktop points, start first, 2 to 128 points",
        items = {
          type = "object",
          properties = {
            x = { type = "integer" },
            y = { type = "integer" },
          },
        },
      },
      button = { type = "string", description = "mouse: left | right | middle (default left)" },
      amount = { type = "integer", description = "mouse scroll: clicks (default 3)" },
      axis = { type = "string", description = "mouse scroll: vertical | horizontal (default vertical)" },
      text = { type = "string", description = "keyboard: literal text to type; clipboard: text to set" },
      key = { type = "string", description = "keyboard: key name or combo, e.g. enter, ctrl+shift+s" },
      image_path = { type = "string", description = "clipboard: PNG file to copy onto the clipboard" },
      get = { type = "boolean", description = "clipboard: request text (default true)" },
      actions = {
        type = "array",
        description = "batch: ordered steps using the same action fields",
        items = {
          type = "object",
          properties = {
            action = { type = "string" },
            path = { type = "string" },
            preview = { type = "boolean" },
            mouse_action = { type = "string" },
            x = { type = "integer" },
            y = { type = "integer" },
            points = {
              type = "array",
              items = {
                type = "object",
                properties = {
                  x = { type = "integer" },
                  y = { type = "integer" },
                },
              },
            },
            button = { type = "string" },
            amount = { type = "integer" },
            axis = { type = "string" },
            text = { type = "string" },
            key = { type = "string" },
          },
        },
      },
    },
  },
  permission = "run",
  permission_scopes = function(input)
    if not input.action then
      return nil
    end
    if input.action ~= "batch" or validate_batch(input.actions) then
      return { scopes = { input.action }, force_prompt = opts.confirm_input and is_sensitive(input.action) }
    end
    local scopes, seen, sensitive = {}, {}, false
    for _, step in ipairs(input.actions) do
      if not seen[step.action] then
        seen[step.action] = true
        scopes[#scopes + 1] = step.action
        sensitive = sensitive or is_sensitive(step.action)
      end
    end
    return { scopes = scopes, force_prompt = opts.confirm_input and sensitive }
  end,

  header = function(input)
    return summarize(input)
  end,

  restore = function(input, output, is_error)
    local buf, view = create_computer_view(input)
    if is_error then
      view:append({ { output, "dim" } })
    else
      view:append_text(output)
    end
    view:finish()
    return buf
  end,

  handler = function(input)
    local action = input.action
    if not action or not ACTIONS[action] then
      return {
        llm_output = "error: action must be one of screenshot, mouse, keyboard, position, display, clipboard, batch",
        is_error = true,
      }
    end

    if action == "batch" then
      return run_batch(input.actions)
    end
    return run_step(input)
  end,
})
