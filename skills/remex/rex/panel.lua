local wingmen = require("wingmen")

local TERMINAL = "com.superlogical.terminal"
local SETTLE_SECONDS = 0.15
local REFRESH_SECONDS = 1
local TRIGGERS = {
  "block_created",
  "block_closed",
  "session_created",
  "terminal.process_changed",
  "terminal.child_exited",
  "terminal.size_changed",
  "terminal.program_status_changed",
  "terminal.program_status_removed",
}

local api = wingmen.rex_api(rex)
local seen = {}
local pending

local function size()
  local result = rex.block.call(TERMINAL, "size", { session_id = rex.session_id, block_id = rex.block_id })
  return result and result.columns or 80, result and result.rows or 24
end

local function draw()
  pending = nil
  local now = os.time()
  local world = wingmen.scan(api)
  wingmen.track(seen, world, now)
  local columns, rows = size()
  local lines = wingmen.render(world, now, columns)
  local out = { "\27[?25l\27[H" }
  for i = 1, math.min(#lines, rows) do
    out[#out + 1] = "\27[2K" .. lines[i] .. (i < rows and "\r\n" or "")
  end
  out[#out + 1] = "\27[J"
  io.write(table.concat(out))
  io.flush()
end

local function soon()
  if pending then
    pending:cancel()
  end
  pending = rex.after(SETTLE_SECONDS, draw)
end

for _, event in ipairs(TRIGGERS) do
  rex.on(event, soon)
end
draw()
rex.every(REFRESH_SECONDS, draw)
