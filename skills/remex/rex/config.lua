local dir = string.match(debug.getinfo(1, "S").source, "^@?(.*)/[^/]*$")
local wingmen = dofile(dir .. "/wingmen.lua")

local REAPER = dir .. "/reaper.lua"
local PANEL = dir .. "/panel.lua"
local TERMINAL = "com.superlogical.terminal"

local function rex_binary()
  local result = rex.exec({ "sh", "-c", "ps -o comm= -p \"$PPID\"" })
  local path = result and result.ok and string.match(result.stdout, "^%s*(/.-)%s*$")
  return path or "rex"
end

local REX = rex_binary()

local function start_reaper()
  local running = rex.exec({ "pgrep", "-f", REAPER })
  if running == nil or running.ok then
    return
  end
  rex.exec.start({ REX, "--autostart=false", "do", REAPER, "--all" },
    { detach = true, stdout = false, stderr = false })
end

start_reaper()

local function panel_plan(ctx)
  local view, err = rex.session.view{}
  if err ~= nil then
    error(err, 0)
  end
  local plan = wingmen.panel_toggle(view, ctx.block_id)
  if plan == nil then
    error("no window to show the panel in", 0)
  end
  return plan
end

rex.action{
  name = "remex_panel",
  title = "Remex Wingmen",
  description = "Show or hide the overview of every lead's Remex wingmen.",
  keywords = "remex wingmen panel",
  run = function(ctx)
    local plan = panel_plan(ctx)
    if plan.close_block then
      local target = { session_id = ctx.session_id, block_id = plan.close_block }
      local process = rex.block.call(TERMINAL, "process", target)
      local _, close_err = rex.call("block.close", target)
      if close_err ~= nil then
        error(close_err, 0)
      end
      if wingmen.runs_panel(process) then
        return
      end
      plan = panel_plan(ctx)
    end
    local _, open_err = rex.session.new_split{
      anchor_id = plan.open_beside,
      direction = "horizontal",
      side = "after",
      layout = {
        block = {
          flavor = "com.superlogical.terminal.shell",
          label = wingmen.PANEL_LABEL,
          options = { command = { REX, "do", PANEL, "--all" } },
        },
      },
    }
    if open_err ~= nil then
      error(open_err, 0)
    end
  end,
}
