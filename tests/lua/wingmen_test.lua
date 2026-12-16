package.path = rex.args.dir .. "/?.lua"
local w = require("wingmen")

local failures, checks = {}, 0

local function render_value(value)
  if type(value) ~= "table" then
    return tostring(value)
  end
  local encoded = rex.json.encode(value)
  return encoded or "<table>"
end

local function same(a, b)
  if type(a) ~= type(b) then
    return false
  end
  if type(a) ~= "table" then
    return a == b
  end
  for k, v in pairs(a) do
    if not same(v, b[k]) then
      return false
    end
  end
  for k in pairs(b) do
    if a[k] == nil then
      return false
    end
  end
  return true
end

local function eq(actual, expected, name)
  checks = checks + 1
  if not same(actual, expected) then
    failures[#failures + 1] = name .. ": expected " .. render_value(expected) .. ", got " .. render_value(actual)
  end
end

local function pack(...)
  return { n = select("#", ...), ... }
end

local function proc(foreground_pid, ancestor_pids, foreground_name)
  local ancestors = {}
  for _, pid in ipairs(ancestor_pids or {}) do
    ancestors[#ancestors + 1] = { pid = pid, name = "fish" }
  end
  return { foreground = foreground_pid and { pid = foreground_pid, name = foreground_name or "claude" }, ancestors = ancestors }
end

local function record(fields)
  fields.effective_app = fields.effective_app or fields.app
  return fields
end

for _, case in ipairs({
  { "w1@0556ae", { "w1", "0556ae" } },
  { "w1@0556AE", { "w1", "0556ae" } },
  { "fix-tests@abcdef", { "fix-tests", "abcdef" } },
  { "a@b@abcdef", { "a@b", "abcdef" } },
  { "w1", {} },
  { "w1@0556a", {} },
  { "w1@0556aef", {} },
  { "w1@0556ag", {} },
  { "@0556ae", {} },
}) do
  eq({ w.parse_label(case[1]) }, case[2], "parse_label " .. case[1])
end

eq(w.short_id("block:01a2787d-afe4-753b-9489-39830b0556AE"), "0556ae", "short_id keeps the last six characters in lower case")

local lead_record = record({ app = "claude-code", owner = { pid = 20 } })
for _, case in ipairs({
  { "a lead whose reporting process is in the foreground is alive", { lead_record }, proc(20, { 10, 1 }), true },
  { "a lead whose reporting process is an ancestor of the foreground is alive", { lead_record }, proc(30, { 20, 10 }), true },
  { "a stale record from an exited lead is not alive", { lead_record }, proc(10, { 1 }, "fish"), false },
  { "a lead block with no records is not alive", {}, proc(20, { 10 }), false },
  { "a remex record never makes a lead alive", { record({ app = "remex", owner = { pid = 20 } }) }, proc(20, { 10 }), false },
  { "a block whose program exited is not alive", { lead_record }, { last_exit = { exit_code = 0 }, foreground = { pid = 20 } }, false },
  { "a block with no process information is not alive", { lead_record }, nil, false },
}) do
  eq(w.lead_alive({ records = case[2] }, case[3]), case[4], case[1])
end

local function remex_record(state, msg, id)
  return record({ id = id, state = state, msg = msg, app = "remex", owner = { pid = 40 }, updated_at = "T" })
end
local remex_process = proc(40, {}, "remex")
for _, case in ipairs({
  { "a live record gives its state and message", { remex_record("blocked", "Which format?") }, remex_process, { "blocked", "Which format?", "T" } },
  { "only the first line of the message is kept", { remex_record("error", "first\nsecond") }, remex_process, { "error", "first", "T" } },
  { "a working record without a message", { remex_record("working") }, remex_process, { "working", nil, "T" } },
  { "a child record is not the wingman's state", { remex_record("done", nil, "sub") }, remex_process, { "starting" } },
  { "a stale record under a shell is exited", { remex_record("done") }, proc(41, {}, "fish"), { "exited" } },
  { "remex in the foreground before its first report is starting", {}, remex_process, { "starting" } },
  { "a terminal before its program starts is starting", {}, { ancestors = {} }, { "starting" } },
  { "a block whose program exited is exited", { remex_record("done") }, { last_exit = { exit_code = 1 } }, { "exited" } },
  { "an unknown state is not reported", { remex_record("sleeping") }, proc(41, {}, "fish"), { "exited" } },
}) do
  local got = pack(w.wingman_state({ records = case[2] }, case[3]))
  local expected = case[4]
  eq({ got[1], got[2], got[3] }, { expected[1], expected[2], expected[3] }, "wingman_state: " .. case[1])
end

eq(w.is_remex({ records = { remex_record("idle") } }), true, "is_remex finds a remex root record")
eq(w.is_remex({ records = { remex_record("idle", nil, "sub") } }), false, "is_remex ignores child records")
eq(w.is_remex(nil), false, "is_remex of a missing status is false")

for _, case in ipairs({
  { "2026-12-15T15:00:23.5+08:00", 1797318023.5 },
  { "1970-01-01T00:00:00Z", 0 },
  { "2000-02-29T23:59:59-05:30", 951888599 },
  { "1969-12-31T23:59:59Z", -1 },
  { "2026-12-15T15:00:23", nil },
  { "yesterday", nil },
}) do
  eq(w.parse_time(case[1]), case[2], "parse_time " .. case[1])
end

for _, case in ipairs({
  { -5, "0s" }, { 0, "0s" }, { 59.9, "59s" }, { 60, "1m00s" }, { 3599, "59m59s" },
  { 3600, "1h00m" }, { 86399, "23h59m" }, { 86400, "1d00h" }, { 90061, "1d01h" },
}) do
  eq(w.format_age(case[1]), case[2], "format_age " .. case[1])
end

for _, case in ipairs({
  { "abc", 3 }, { "中文", 4 }, { "é", 1 }, { "", 0 },
}) do
  eq(w.display_width(case[1]), case[2], "display_width " .. case[1])
end

for _, case in ipairs({
  { "short text fits", "abc", 5, "abc" },
  { "text of exactly the width fits", "abcde", 5, "abcde" },
  { "long text ends in an ellipsis within the width", "abcdefgh", 5, "abcd…" },
  { "a wide character that does not fit is left out", "中文中文", 6, "中文…" },
  { "zero width is empty", "abc", 0, "" },
}) do
  eq(w.fit(case[2], case[3]), case[4], "fit: " .. case[1])
end

local function fake_api(sessions, blocks, statuses, processes)
  local calls = {}
  return {
    sessions = function()
      return sessions
    end,
    blocks = function(session_id)
      return blocks[session_id]
    end,
    status = function(block)
      calls[#calls + 1] = "status " .. block.label
      return statuses[block.block_id]
    end,
    process = function(block)
      calls[#calls + 1] = "process " .. block.label
      return processes[block.block_id]
    end,
  }, calls
end

local alive_lead = "block:00000000-0000-0000-0000-000000aaaaaa"
local dead_lead = "block:00000000-0000-0000-0000-000000bbbbbb"
local api, calls = fake_api(
  { { session_id = "s1", label = "work" }, { session_id = "s2", label = "other" } },
  {
    s1 = {
      { block_id = alive_lead, label = "shell", placement = "placed" },
      { block_id = dead_lead, label = "shell", placement = "placed" },
      { block_id = "b-w1", label = "w1@aaaaaa", placement = "detached" },
      { block_id = "b-w2", label = "w2@bbbbbb", placement = "detached" },
    },
    s2 = {
      { block_id = "b-w3", label = "w3@cccccc", placement = "detached" },
      { block_id = "b-old", label = "w1", placement = "detached" },
      { block_id = "b-tool", label = "logs", placement = "detached" },
      { block_id = "b-editor", label = "editor", placement = "placed" },
    },
  },
  {
    [alive_lead] = { records = { lead_record } },
    [dead_lead] = { records = { record({ app = "claude-code", owner = { pid = 99 } }) } },
    ["b-w1"] = { records = { remex_record("working") } },
    ["b-w2"] = { records = { remex_record("done", "ok") } },
    ["b-w3"] = { records = {} },
    ["b-old"] = { records = { remex_record("idle") } },
    ["b-tool"] = { records = {} },
  },
  {
    [alive_lead] = { foreground = { pid = 20, name = "claude", cwd = "/src/app/" }, ancestors = { { pid = 10 } } },
    [dead_lead] = { foreground = { pid = 11, name = "fish", cwd = "/src/lib" }, ancestors = {} },
    ["b-w1"] = remex_process,
    ["b-w2"] = remex_process,
    ["b-w3"] = remex_process,
    ["b-old"] = remex_process,
  }
)
local world = w.scan(api)
local summary = {}
for _, wingman in ipairs(world.wingmen) do
  summary[#summary + 1] = { wingman.name, wingman.lead or "", wingman.state, wingman.session_id }
end
eq(summary, {
  { "w1", "aaaaaa", "working", "s1" },
  { "w2", "bbbbbb", "done", "s1" },
  { "w3", "cccccc", "starting", "s2" },
  { "w1", "", "idle", "s2" },
}, "scan finds labelled wingmen and unlabelled detached remex terminals")
eq(world.leads.aaaaaa and { world.leads.aaaaaa.alive, world.leads.aaaaaa.dir, world.leads.aaaaaa.session_label },
  { true, "app", "work" }, "scan describes a live lead by its directory and session")
eq(world.leads.bbbbbb and world.leads.bbbbbb.alive, false, "scan marks a lead whose program exited")
eq(world.leads.cccccc, nil, "scan leaves out a lead whose block is gone")
local asked_placed = false
for _, call in ipairs(calls) do
  if call == "status editor" or call == "process editor" then
    asked_placed = true
  end
end
eq(asked_placed, false, "scan never queries a placed block that is neither a wingman nor a lead")

local orphan_names = {}
for _, wingman in ipairs(w.orphans(world)) do
  orphan_names[#orphan_names + 1] = wingman.name .. "@" .. wingman.lead
end
eq(orphan_names, { "w2@bbbbbb", "w3@cccccc" }, "orphans are the wingmen whose lead exited or whose lead block is gone")

local seen = {}
local tracked = { wingmen = {
  { block_id = "x", state = "working", updated_at = "1970-01-01T00:01:40Z" },
  { block_id = "y", state = "exited" },
} }
w.track(seen, tracked, 500)
eq({ tracked.wingmen[1].since, tracked.wingmen[2].since }, { 100, 500 }, "track starts a state at its report time, or now without one")
tracked.wingmen[1].updated_at = "1970-01-01T00:05:00Z"
w.track(seen, tracked, 600)
eq(tracked.wingmen[1].since, 100, "track keeps the start of a state that did not change")
tracked.wingmen[1].state = "done"
tracked.wingmen[1].updated_at = nil
table.remove(tracked.wingmen, 2)
w.track(seen, tracked, 700)
eq({ tracked.wingmen[1].since, seen.y }, { 700, nil }, "track restarts a changed state and forgets a closed wingman")

local panel_world = {
  wingmen = {
    { name = "w2", lead = "aaaaaa", state = "done", msg = "All tests pass", since = 940 },
    { name = "w1", lead = "aaaaaa", state = "working", since = 870 },
    { name = "fix", lead = "bbbbbb", state = "blocked", msg = "Which date format should the parser accept?", since = 1000 },
    { name = "old", state = "idle", since = 0 },
    { name = "w9", lead = "cccccc", state = "exited", since = 990 },
  },
  leads = {
    aaaaaa = { alive = true, dir = "app", session_label = "work" },
    bbbbbb = { alive = false, dir = "lib", session_label = "work" },
  },
}
eq(w.render(panel_world, 1000, 40), {
  "Remex wingmen  3 leads  5 wingmen",
  "",
  "app  aaaaaa  work",
  "  2 wingmen  1 working  1 done",
  "  w1  working    2m10s",
  "  w2  done       1m00s  All tests pass",
  "",
  "lib  bbbbbb  work  lead exited",
  "  1 wingman  1 blocked",
  "  fix  blocked       0s  Which date for…",
  "",
  "cccccc  lead closed",
  "  1 wingman  1 exited",
  "  w9  exited       10s",
  "",
  "no lead",
  "  1 wingman  1 idle",
  "  old  idle      16m40s",
}, "render groups wingmen by lead with counts, ages, and first message lines")
eq(w.render({ wingmen = {}, leads = {} }, 0, 40), { "Remex wingmen  0 leads  0 wingmen", "", "No wingmen." },
  "render says so when there are no wingmen")

local function tiled(layout, blocks)
  return { layer_id = "t", kind = "tiled", layout = layout, blocks = blocks }
end
local view = {
  active_window_id = "win3",
  windows = {
    { window_id = "win1", layers = {
      tiled({ block_id = "lead" }, { { block_id = "lead", label = "shell" } }),
      { layer_id = "f1", kind = "floating", blocks = { { block_id = "popup", label = "shell" } } },
    } },
    { window_id = "win2", layers = {
      tiled({ split = { split_id = "top" } }, { { block_id = "left", label = "shell" }, { block_id = "p", label = w.PANEL_LABEL } }),
    } },
    { window_id = "win3", layers = {
      tiled({ split = { split_id = "top3" } }, { { block_id = "a", label = "shell" }, { block_id = "b", label = "shell" } }),
    } },
  },
}
eq(w.panel_toggle(view, "lead"), { open_beside = "lead" }, "panel_toggle anchors a window's only block")
eq(w.panel_toggle(view, "a"), { open_beside = "top3" }, "panel_toggle anchors the top split so the panel spans the window's height")
eq(w.panel_toggle(view, "popup"), { open_beside = "lead" }, "panel_toggle from a floating layer opens beside its window's tiled layout")
eq(w.panel_toggle(view, "left"), { close_block = "p" }, "panel_toggle closes the panel already in that window")
eq(w.panel_toggle(view, "p"), { close_block = "p" }, "panel_toggle closes the panel from the panel itself")
eq(w.panel_toggle(view, "detached"), { open_beside = "top3" }, "panel_toggle falls back to the active window")
eq(w.panel_toggle({ windows = { { window_id = "w", layers = { { kind = "floating", blocks = {} } } } }, active_window_id = "w" }, "x"),
  nil, "panel_toggle has nothing to do without a tiled layout")
eq(w.panel_toggle({ windows = {} }, "x"), nil, "panel_toggle has nothing to do without a window")

for _, case in ipairs({
  { "a live rex process runs the panel", { foreground = { name = "rex" } }, true },
  { "a shell left after a restart does not", { foreground = { name = "fish" } }, false },
  { "an exited block does not", { last_exit = { exit_code = 0 }, foreground = { name = "rex" } }, false },
  { "a block with no foreground does not", {}, false },
  { "a missing process does not", nil, false },
}) do
  eq(w.runs_panel(case[2]), case[3], "runs_panel: " .. case[1])
end

if #failures > 0 then
  error(#failures .. " of " .. checks .. " checks failed:\n" .. table.concat(failures, "\n"), 0)
end
return { checks = checks }
