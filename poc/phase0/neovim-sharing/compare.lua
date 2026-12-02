-- Invoke with: nvim --clean -i NONE --headless -l compare.lua [--full]
local executable = vim.env.FYLER_PHASE0_NVIM or vim.v.progpath
local active = {}
local uv = vim.uv
local function emit(event, data)
  data.event = event
  io.stdout:write(vim.json.encode(data), "\n")
  io.stdout:flush()
end
local function rpc(channel, name, ...)
  return vim.rpcrequest(channel, name, ...)
end
local function lua(channel, code, ...)
  return rpc(channel, "nvim_exec_lua", code, { ... })
end
local function stop(channel, force)
  if force then
    assert(uv.kill(vim.fn.jobpid(channel), "sigkill") == 0)
  else
    vim.rpcnotify(channel, "nvim_command", "qa!")
  end
  assert(vim.fn.jobwait({channel}, 5000)[1] ~= -1, "child did not stop")
  active[channel] = nil
end
local function engine()
  local start = uv.hrtime()
  local channel = vim.fn.jobstart({ executable, "--clean", "-i", "NONE", "--embed", "--headless" }, { rpc = true })
  assert(channel > 0, "cannot launch child")
  active[channel] = true
  local spawn = uv.hrtime()
  rpc(channel, "nvim_get_api_info")
  local connected = uv.hrtime()
  local win = rpc(channel, "nvim_get_current_win")
  local buf = rpc(channel, "nvim_win_get_buf", win)
  rpc(channel, "nvim_buf_set_lines", buf, 0, -1, true, {"first", "second", "third"})
  return channel, win, buf, {
    pid = vim.fn.jobpid(channel),
    spawn_ms = (spawn - start) / 1e6,
    rpc_ms = (connected - start) / 1e6,
    first_edit_ms = (uv.hrtime() - start) / 1e6,
  }
end
local function tab(shared, split)
  local a, w, b, first = engine()
  local t = { a = {a, w, b}, timings = {first} }
  if split and shared then
    t.b = {a, lua(a, 'return vim.api.nvim_open_win(0, false, {split="right", win=0})')}
    t.b[3] = rpc(a, "nvim_create_buf", true, false)
    rpc(a, "nvim_win_set_buf", t.b[2], t.b[3])
    rpc(a, "nvim_buf_set_lines", t.b[3], 0, -1, true, {"first", "second", "third"})
  elseif split then
    local second, win, buf, timing = engine()
    t.b = {second, win, buf}
    t.timings[2] = timing
  end
  return t
end
local function lines(pane)
  return rpc(pane[1], "nvim_buf_get_lines", pane[3], 0, -1, true)
end
local function mode(pane)
  return rpc(pane[1], "nvim_get_mode").mode
end
local function input(pane, keys)
  rpc(pane[1], "nvim_set_current_win", pane[2])
  assert(rpc(pane[1], "nvim_input", keys) > 0)
end
local function wait_for(check)
  assert(vim.wait(3000, check, 15), "expected buffer or mode was not observed")
end
local function compare(shared)
  local candidate = shared and "tab" or "pane"
  local t = tab(shared, true)
  local a, b = t.a, t.b
  emit("startup", {candidate = candidate, engines = t.timings})

  lua(a[1], 'vim.keymap.set("n", "<F5>", "gg0iRouted<Esc>")')
  input(a, "<F5>")
  wait_for(function() return lines(a)[1] == "Routedfirst" and mode(a) == "n" end)
  assert(lines(b)[1] == "first")
  input(a, "u")
  wait_for(function() return lines(a)[1] == "first" end)
  input(a, "gg0<C-v>j")
  wait_for(function() return mode(a) == string.char(22) end)
  input(a, "<Esc>:")
  wait_for(function() return mode(a) == "c" end)
  input(a, "<Esc>gg0yy")
  wait_for(function() return lua(a[1], 'return vim.fn.getreg([[0]])'):find("first", 1, true) ~= nil end)
  local register_shared = lua(b[1], 'return vim.fn.getreg([[0]])'):find("first", 1, true) ~= nil
  assert(register_shared == shared)

  input(a, "gg0qaiQ<Esc>q")
  wait_for(function() return lua(a[1], 'return vim.fn.getreg("a")'):find("Q", 1, true) ~= nil end)
  input(b, "gg0@a")
  if shared then
    wait_for(function() return lines(b)[1] == "Qfirst" end)
    input(b, "u")
    wait_for(function() return lines(b)[1] == "first" end)
  else
    -- A command after @a provides an observable input-queue boundary.
    input(b, "G")
    wait_for(function() return rpc(b[1], "nvim_win_get_cursor", b[2])[1] == 3 end)
    assert(lines(b)[1] == "first")
  end
  input(a, "u")
  wait_for(function() return lines(a)[1] == "first" end)
  emit("macro", { candidate = candidate, cross_pane = shared })

  -- Deliberately switch with an incomplete operator. This tests the unsafe
  -- set-current-window/input-only approach, including a real buffer oracle.
  input(a, "gg0d")
  wait_for(function() return mode(a):sub(1, 2) == "no" end)
  input(b, "w")
  if shared then
    wait_for(function() return mode(b) == "n" end)
  end
  local wrong_buffer = lines(b)[1] ~= "first"
  local continuation = { a = lines(a), b = lines(b), mode_a = mode(a), mode_b = mode(b) }
  emit("operator_switch", { candidate = candidate, wrong_buffer = wrong_buffer, observed = continuation })
  input(a, "<Esc>")

  local guards = { a = lines(a), b = lines(b) }
  input(a, "gg0d")
  wait_for(function() return mode(a):sub(1, 2) == "no" end)
  if shared then
    -- One possible router refuses a cross-pane focus change during an operator;
    -- pending keys aren't replayed on the other pane.
    assert(vim.deep_equal(guards.b, lines(b)))
    emit("guarded_switch", { candidate = candidate, deferred = true })
  else
    input(b, "G")
    wait_for(function() return rpc(b[1], "nvim_win_get_cursor", b[2])[1] == 3 end)
    assert(vim.deep_equal(guards.b, lines(b)))
    emit("guarded_switch", { candidate = candidate, deferred = false })
  end
  input(a, "<Esc>")
  wait_for(function() return mode(a) == "n" end)

  local before = lines(b)
  stop(a[1], true)
  local b_survived = pcall(lines, b)
  assert(b_survived ~= shared)
  if b_survived then
    assert(vim.deep_equal(before, lines(b)))
    stop(b[1], false)
  end
  local replacement = engine()
  stop(replacement, false)
  emit("contracts", {
    candidate = candidate, routed_edit = true, undo = true, visual_block = true,
    cmdline = true, register_shared = register_shared, sibling_survived = b_survived,
    restart_started = true,
  })
end
local function start_restore(shared)
  local candidate = shared and "tab" or "pane"
  assert(next(active) == nil)
  local t = tab(shared, false)
  local a = t.a
  lua(a[1], 'vim.cmd("set nomodified"); vim.api.nvim_win_set_cursor(0, {2, 2}); vim.fn.setreg("a", "preserve")')
  local function snapshot(pane)
    return lua(pane[1], [[
      return {lines=vim.api.nvim_buf_get_lines(0,0,-1,true), view=vim.fn.winsaveview(),
        mode=vim.api.nvim_get_mode().mode, register=vim.fn.getreg("a"),
        dirty=vim.bo.modified, undo=vim.fn.undotree().seq_cur}
    ]])
  end
  local clean_with_history = snapshot(a)
  assert(clean_with_history.undo ~= 0)
  -- Create a history-free clean fixture. The preceding checkpoint still
  -- demonstrates a clean buffer that must stay alive in this prototype.
  lua(a[1], [[
    local lines=vim.api.nvim_buf_get_lines(0,0,-1,true)
    local view=vim.fn.winsaveview()
    local b=vim.api.nvim_create_buf(true,false)
    vim.bo[b].undolevels=-1
    vim.api.nvim_buf_set_lines(b,0,-1,true,lines)
    vim.api.nvim_win_set_buf(0,b)
    vim.fn.winrestview(view)
    vim.bo[b].undolevels=1000
    vim.bo[b].modified=false
  ]])
  a[3] = rpc(a[1], "nvim_win_get_buf", a[2])
  local before = snapshot(a)
  -- A nonzero undo sequence cannot be restored by this minimal checkpoint.
  local retained = before.undo ~= 0
  assert(not retained, "history-free fixture unexpectedly has undo")
  if not retained and not before.dirty and before.mode == "n" then
    stop(a[1], false)
    assert(next(active) == nil)
    local resumed, win, buf = engine()
    a = {resumed, win, buf}
    lua(resumed, [[
      local s = ...
      vim.api.nvim_buf_set_lines(0,0,-1,true,s.lines)
      vim.fn.winrestview(s.view)
      vim.fn.setreg("a", s.register)
      vim.bo.modified=false
    ]], before)
    local after = snapshot(a)
    assert(vim.deep_equal(before.lines, after.lines))
    assert(before.view.lnum == after.view.lnum and before.view.col == after.view.col)
    assert(before.register == after.register and before.dirty == after.dirty and before.mode == after.mode)
  end
  input(a, "gg0iUnsaved<Esc>")
  wait_for(function() return lines(a)[1] == "Unsavedfirst" and mode(a) == "n" end)
  assert(snapshot(a).dirty)
  emit("lifecycle", { candidate = candidate, lazily_launched = true, clean_retained_for_undo = clean_with_history.undo ~= 0, clean_recreated = not retained,
    dirty_retained = true, snapshot = before })
  stop(a[1], false)
end
local function save_and_hang(shared)
  local candidate = shared and "tab" or "pane"
  local t = tab(shared, true)
  local a, b = t.a, t.b
  local initial = lines(a)
  -- The harness hands the buffer generation to a test save waiter and rejects
  -- further edits targeting that buffer until it completes.
  local save = { buffer = a[3], channel = a[1], tick = rpc(a[1], "nvim_buf_get_changedtick", a[3]) }
  local function dispatch(pane, keys)
    if save and pane[1] == save.channel and pane[3] == save.buffer then return false end
    input(pane, keys)
    return true
  end
  assert(not dispatch(a, "gg0iWrong<Esc>"))
  assert(dispatch(b, "gg0iIndependent<Esc>"))
  wait_for(function() return lines(b)[1] == "Independentfirst" and mode(b) == "n" end)
  assert(vim.deep_equal(initial, lines(a)))
  assert(save.tick == rpc(a[1], "nvim_buf_get_changedtick", a[3]))
  save = nil
  assert(dispatch(a, "gg0iAfter<Esc>"))
  wait_for(function() return lines(a)[1] == "Afterfirst" and mode(a) == "n" end)
  emit("save_gate", { candidate = candidate, target_untouched_while_waiting = true, sibling_edit = true })

  local isolated, _, other_buffer = engine()
  local start = uv.hrtime()
  vim.rpcnotify(a[1], "nvim_exec_lua", "vim.uv.sleep(750)", {})
  assert(rpc(isolated, "nvim_buf_get_lines", other_buffer, 0, 1, true)[1] == "first")
  local independent_ms = (uv.hrtime() - start) / 1e6
  assert(lines(a)[1] == "Afterfirst")
  emit("stalled_rpc", { candidate = candidate, unrelated_ms = independent_ms, stalled_ms = (uv.hrtime() - start) / 1e6 })
  stop(isolated, false)
  stop(a[1], false)
  if not shared then stop(b[1], false) end
end

local function resources(shared, count, percentage, attempt)
  local split_count = math.floor(count * percentage / 100 + 0.5)
  local start = uv.hrtime()
  local timings = {}
  for index = 1, count do
    vim.list_extend(timings, tab(shared, index <= split_count).timings)
  end
  local channels = vim.tbl_keys(active)
  assert(#channels == count + (shared and 0 or split_count))
  emit("scale", {
    candidate = shared and "tab" or "pane", tabs = count, split_tabs = split_count,
    processes = #channels, elapsed_ms = (uv.hrtime() - start) / 1e6, engines = timings,
    attempt = attempt,
  })
  if vim.env.FYLER_PHASE0_SAMPLE_MS then
    vim.wait(tonumber(vim.env.FYLER_PHASE0_SAMPLE_MS), function() return false end, 50)
  end
  for _, channel in ipairs(channels) do stop(channel, false) end
end
local ok, err = xpcall(function()
  emit("environment", { version = vim.version(), executable = vim.fs.basename(executable), os = uv.os_uname() })
  for _, shared in ipairs({true, false}) do compare(shared); start_restore(shared); save_and_hang(shared) end
  local full = vim.tbl_contains(arg or {}, "--full")
  for _, count in ipairs(full and {1, 10, 30, 50} or {1, 3}) do
    for _, percentage in ipairs(full and {0, 50, 100} or {100}) do
      for attempt = 1, tonumber(vim.env.FYLER_PHASE0_REPEATS or (full and "3" or "1")) do
        for _, shared in ipairs({true, false}) do resources(shared, count, percentage, attempt) end
      end
    end
  end
end, debug.traceback)
for channel in pairs(active) do pcall(stop, channel, true) end
if not ok then
  io.stderr:write(err, "\n")
  vim.cmd("cquit")
end
