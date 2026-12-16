local M = {}

M.PANEL_LABEL = "remex-panel"
M.GRACE_SECONDS = 30
M.STATE_ORDER = { "working", "blocked", "error", "done", "idle", "starting", "exited" }

local TERMINAL = "com.superlogical.terminal"
local SHORT_ID_LENGTH = 6
local REPORTED_STATES = { idle = true, working = true, done = true, blocked = true, error = true }
local NAME_COLUMN_MAX = 16
local STATE_COLUMN = 9
local AGE_COLUMN = 7
local ELLIPSIS = "\226\128\166"
local FIRST_WIDE_CODE_POINT = 0x2E80

function M.short_id(block_id)
  return string.lower(string.sub(block_id or "", -SHORT_ID_LENGTH))
end

function M.parse_label(label)
  local name, lead = string.match(label or "", "^(.+)@(%x%x%x%x%x%x)$")
  if name then
    return name, string.lower(lead)
  end
  return nil
end

local function app_of(record)
  return record.effective_app or record.app
end

local function process_chain(process)
  local chain = {}
  if process == nil or process.last_exit ~= nil then
    return chain
  end
  if process.foreground then
    chain[process.foreground.pid] = true
  end
  for _, ancestor in ipairs(process.ancestors or {}) do
    chain[ancestor.pid] = true
  end
  return chain
end

local function live_records(status, process)
  local chain, live = process_chain(process), {}
  for _, record in ipairs(status and status.records or {}) do
    if record.owner and chain[record.owner.pid] then
      live[#live + 1] = record
    end
  end
  return live
end

function M.lead_alive(status, process)
  for _, record in ipairs(live_records(status, process)) do
    if app_of(record) ~= "remex" then
      return true
    end
  end
  return false
end

function M.is_remex(status)
  for _, record in ipairs(status and status.records or {}) do
    if record.id == nil and app_of(record) == "remex" then
      return true
    end
  end
  return false
end

local function first_line(text)
  if text == nil then
    return nil
  end
  return string.match(text, "^[^\r\n]*")
end

function M.wingman_state(status, process)
  for _, record in ipairs(live_records(status, process)) do
    if record.id == nil and app_of(record) == "remex" and REPORTED_STATES[record.state] then
      return record.state, first_line(record.msg), record.updated_at
    end
  end
  if process ~= nil and process.last_exit == nil then
    local foreground = process.foreground
    if foreground == nil or foreground.name == "remex" then
      return "starting"
    end
  end
  return "exited"
end

local function days_from_civil(year, month, day)
  if month <= 2 then
    year = year - 1
  end
  local era = math.floor(year / 400)
  local year_of_era = year - era * 400
  local shifted_month = (month + 9) % 12
  local day_of_year = math.floor((153 * shifted_month + 2) / 5) + day - 1
  local day_of_era = year_of_era * 365 + math.floor(year_of_era / 4)
    - math.floor(year_of_era / 100) + day_of_year
  return era * 146097 + day_of_era - 719468
end

function M.parse_time(text)
  local year, month, day, hour, minute, second, fraction, zone = string.match(text or "",
    "^(%d%d%d%d)-(%d%d)-(%d%d)T(%d%d):(%d%d):(%d%d)(%.?%d*)(.*)$")
  if year == nil then
    return nil
  end
  local offset = 0
  if zone ~= "Z" and zone ~= "z" then
    local sign, hours, minutes = string.match(zone, "^([+-])(%d%d):?(%d%d)$")
    if sign == nil then
      return nil
    end
    offset = tonumber(hours) * 3600 + tonumber(minutes) * 60
    if sign == "-" then
      offset = -offset
    end
  end
  local days = days_from_civil(tonumber(year), tonumber(month), tonumber(day))
  return days * 86400 + tonumber(hour) * 3600 + tonumber(minute) * 60 + tonumber(second)
    + (tonumber("0" .. fraction) or 0) - offset
end

function M.format_age(seconds)
  local s = math.max(0, math.floor(seconds or 0))
  if s < 60 then
    return string.format("%ds", s)
  elseif s < 3600 then
    return string.format("%dm%02ds", math.floor(s / 60), s % 60)
  elseif s < 86400 then
    return string.format("%dh%02dm", math.floor(s / 3600), math.floor(s % 3600 / 60))
  end
  return string.format("%dd%02dh", math.floor(s / 86400), math.floor(s % 86400 / 3600))
end

local function char_width(char)
  local b1, b2, b3 = string.byte(char, 1, 3)
  if #char >= 4 then
    return 2
  end
  if #char == 3 then
    local code_point = (b1 % 16) * 4096 + (b2 % 64) * 64 + (b3 % 64)
    if code_point >= FIRST_WIDE_CODE_POINT then
      return 2
    end
  end
  return 1
end

function M.display_width(text)
  local width = 0
  for char in string.gmatch(text, "[%z\1-\127\194-\244][\128-\191]*") do
    width = width + char_width(char)
  end
  return width
end

function M.fit(text, width)
  if width <= 0 then
    return ""
  end
  if M.display_width(text) <= width then
    return text
  end
  local out, used = {}, 0
  for char in string.gmatch(text, "[%z\1-\127\194-\244][\128-\191]*") do
    local w = char_width(char)
    if used + w > width - 1 then
      break
    end
    out[#out + 1] = char
    used = used + w
  end
  return table.concat(out) .. ELLIPSIS
end

local function pad(text, width)
  return text .. string.rep(" ", math.max(0, width - M.display_width(text)))
end

local function pad_left(text, width)
  return string.rep(" ", math.max(0, width - M.display_width(text))) .. text
end

local function basename(path)
  if path == nil or path == "" then
    return nil
  end
  return string.match(path, "([^/]+)/*$") or path
end

local function process_dir(process)
  return process and process.foreground and basename(process.foreground.cwd)
end

function M.scan(api)
  local world = { wingmen = {}, leads = {} }
  local blocks, by_short = {}, {}
  for _, session in ipairs(api.sessions() or {}) do
    for _, block in ipairs(api.blocks(session.session_id) or {}) do
      block.session_id = session.session_id
      block.session_label = session.label
      blocks[#blocks + 1] = block
      by_short[M.short_id(block.block_id)] = block
    end
  end
  for _, block in ipairs(blocks) do
    local name, lead = M.parse_label(block.label)
    local status = (name or block.placement == "detached") and api.status(block) or nil
    if name or M.is_remex(status) then
      local state, msg, updated_at = M.wingman_state(status, api.process(block))
      world.wingmen[#world.wingmen + 1] = {
        block_id = block.block_id,
        session_id = block.session_id,
        name = name or block.label,
        lead = lead,
        state = state,
        msg = msg,
        updated_at = updated_at,
      }
      local lead_block = lead and by_short[lead]
      if lead_block and world.leads[lead] == nil then
        local process = api.process(lead_block)
        world.leads[lead] = {
          block_id = lead_block.block_id,
          alive = M.lead_alive(api.status(lead_block), process),
          dir = process_dir(process) or lead_block.label,
          session_label = lead_block.session_label,
        }
      end
    end
  end
  return world
end

local function window_holding(view, block_id)
  for _, window in ipairs(view.windows or {}) do
    for _, layer in ipairs(window.layers or {}) do
      for _, block in ipairs(layer.blocks or {}) do
        if block.block_id == block_id then
          return window
        end
      end
    end
  end
  for _, window in ipairs(view.windows or {}) do
    if window.window_id == view.active_window_id then
      return window
    end
  end
  return nil
end

function M.panel_toggle(view, block_id)
  local window = window_holding(view, block_id)
  if window == nil then
    return nil
  end
  for _, layer in ipairs(window.layers or {}) do
    if layer.kind == "tiled" then
      for _, block in ipairs(layer.blocks or {}) do
        if block.label == M.PANEL_LABEL then
          return { close_block = block.block_id }
        end
      end
      local layout = layer.layout or {}
      local anchor = layout.split and layout.split.split_id or layout.block_id
      return anchor and { open_beside = anchor } or nil
    end
  end
  return nil
end

function M.runs_panel(process)
  local foreground = process and process.last_exit == nil and process.foreground
  return foreground ~= nil and foreground ~= false and foreground.name == "rex"
end

function M.rex_api(rex)
  local attached = {}
  local function block_method(block, method)
    return (rex.block.call(TERMINAL, method, { session_id = block.session_id, block_id = block.block_id }))
  end
  return {
    sessions = function()
      local result = rex.call("session.list")
      return result and result.sessions or {}
    end,
    blocks = function(session_id)
      if not attached[session_id] then
        local _, err = rex.session.attach{ session_id = session_id }
        attached[session_id] = err == nil
      end
      local result = rex.session.list_blocks{ session_id = session_id }
      return result and result.blocks or {}
    end,
    status = function(block)
      return block_method(block, "program_status")
    end,
    process = function(block)
      return block_method(block, "process")
    end,
    close = function(block)
      return rex.call("block.close", { session_id = block.session_id, block_id = block.block_id })
    end,
  }
end

function M.orphans(world)
  local out = {}
  for _, wingman in ipairs(world.wingmen) do
    local lead = wingman.lead and world.leads[wingman.lead]
    if wingman.lead and (lead == nil or not lead.alive) then
      out[#out + 1] = wingman
    end
  end
  return out
end

function M.track(seen, world, now)
  local present = {}
  for _, wingman in ipairs(world.wingmen) do
    present[wingman.block_id] = true
    local previous = seen[wingman.block_id]
    if previous == nil or previous.state ~= wingman.state then
      previous = { state = wingman.state, since = M.parse_time(wingman.updated_at) or now }
      seen[wingman.block_id] = previous
    end
    wingman.since = previous.since
  end
  for block_id in pairs(seen) do
    if not present[block_id] then
      seen[block_id] = nil
    end
  end
end

local function count_line(wingmen)
  local counts = {}
  for _, wingman in ipairs(wingmen) do
    counts[wingman.state] = (counts[wingman.state] or 0) + 1
  end
  local parts = { #wingmen == 1 and "1 wingman" or (#wingmen .. " wingmen") }
  for _, state in ipairs(M.STATE_ORDER) do
    if counts[state] then
      parts[#parts + 1] = counts[state] .. " " .. state
    end
  end
  return table.concat(parts, "  ")
end

local function group_title(key, lead)
  if key == "" then
    return "no lead"
  end
  if lead == nil then
    return key .. "  lead closed"
  end
  local title = lead.dir .. "  " .. key .. "  " .. (lead.session_label or "")
  if not lead.alive then
    title = title .. "  lead exited"
  end
  return title
end

function M.render(world, now, width)
  local groups, keys = {}, {}
  for _, wingman in ipairs(world.wingmen) do
    local key = wingman.lead or ""
    if groups[key] == nil then
      groups[key] = {}
      keys[#keys + 1] = key
    end
    table.insert(groups[key], wingman)
  end
  local function rank(key)
    if key == "" then
      return 2, ""
    end
    local lead = world.leads[key]
    if lead == nil then
      return 1, key
    end
    return 0, lead.dir .. " " .. key
  end
  table.sort(keys, function(a, b)
    local rank_a, name_a = rank(a)
    local rank_b, name_b = rank(b)
    if rank_a ~= rank_b then
      return rank_a < rank_b
    end
    return name_a < name_b
  end)
  local lead_count = groups[""] and #keys - 1 or #keys
  local lines = { M.fit("Remex wingmen  " .. lead_count .. (lead_count == 1 and " lead  " or " leads  ")
    .. #world.wingmen .. (#world.wingmen == 1 and " wingman" or " wingmen"), width) }
  if #world.wingmen == 0 then
    lines[#lines + 1] = ""
    lines[#lines + 1] = M.fit("No wingmen.", width)
    return lines
  end
  for _, key in ipairs(keys) do
    local wingmen = groups[key]
    table.sort(wingmen, function(a, b)
      return a.name < b.name
    end)
    local name_column = 0
    for _, wingman in ipairs(wingmen) do
      name_column = math.max(name_column, math.min(NAME_COLUMN_MAX, M.display_width(wingman.name)))
    end
    lines[#lines + 1] = ""
    lines[#lines + 1] = M.fit(group_title(key, world.leads[key]), width)
    lines[#lines + 1] = M.fit("  " .. count_line(wingmen), width)
    for _, wingman in ipairs(wingmen) do
      local row = "  " .. pad(M.fit(wingman.name, name_column), name_column + 2)
        .. pad(wingman.state, STATE_COLUMN)
        .. pad_left(wingman.since and M.format_age(now - wingman.since) or "", AGE_COLUMN)
      if wingman.msg and wingman.msg ~= "" then
        row = row .. "  " .. wingman.msg
      end
      lines[#lines + 1] = M.fit(row, width)
    end
  end
  return lines
end

return M
