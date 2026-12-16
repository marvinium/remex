local wingmen = require("wingmen")

local SETTLE_SECONDS = 0.3
local SWEEP_EVERY_SECONDS = 60
local TRIGGERS = {
  "block_closed",
  "session_created",
  "terminal.process_changed",
  "terminal.child_exited",
  "terminal.program_status_changed",
  "terminal.program_status_removed",
}

local api = wingmen.rex_api(rex)
local started = os.time()
local grace = tonumber(rex.args.grace) or wingmen.GRACE_SECONDS
local pending

local function sweep()
  pending = nil
  if os.time() - started < grace then
    return
  end
  for _, wingman in ipairs(wingmen.orphans(wingmen.scan(api))) do
    api.close(wingman)
    rex.log("info", "closed " .. wingman.name .. "@" .. wingman.lead)
  end
end

local function soon()
  if pending then
    pending:cancel()
  end
  pending = rex.after(SETTLE_SECONDS, sweep)
end

for _, event in ipairs(TRIGGERS) do
  rex.on(event, soon)
end
rex.after(grace, sweep)
rex.every(SWEEP_EVERY_SECONDS, sweep)
