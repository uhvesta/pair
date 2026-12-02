-- pair for Neovim: the editor adapter.
--
-- The core (`pair core`) decides everything; this file only carries out
-- what it asks (open a file, apply an edit, draw the agent cursor, show a
-- narration, run a confirmed command) and reports what happens in the
-- editor (edits with their origin, saves, the human's messages and
-- decisions). Protocol: docs/protocol.md, `pair.editor/1`, NDJSON JSON-RPC
-- over the core's stdio. Columns are UTF-8 bytes, as Neovim counts them.

local M = {}

local api = vim.api
local ns = api.nvim_create_namespace("pair")
local NIL = vim.NIL

---@class PairState
local S = {
  job = nil, ---@type integer?
  root = nil, ---@type string?
  next_id = 1,
  partial = "",
  pending = {}, ---@type table<integer, fun(ok: boolean, result: any)>
  attached = {}, ---@type table<integer, boolean>
  applying = nil, ---@type string? origin of the change being made by us
  saving = false,
  cursor = NIL,
  cursor_mark = nil,
  highlights = {}, ---@type table<string, table>
  hl_marks = {}, ---@type table<string, integer[]>
  narrations = {},
  status = NIL,
  commands = {}, ---@type table<string, table>
  externals = {},
  terminal = "",
  log_buf = nil,
}

M.config = {
  bin = nil, -- path to `pair`; default $PAIR_BIN or `pair` on PATH
  settings = {}, -- confirm_commands, autosave, watch, wpm (typing speed, words a minute), speed
  keymaps = true,
}

local function has_ui()
  return #api.nvim_list_uis() > 0
end

local function realpath(p)
  return vim.uv.fs_realpath(p) or vim.fn.fnamemodify(p, ":p")
end

local function dict(t)
  if t == nil or next(t) == nil then
    return vim.empty_dict()
  end
  return t
end

local function send(msg)
  if not S.job then
    return
  end
  msg.jsonrpc = "2.0"
  vim.fn.chansend(S.job, vim.json.encode(msg) .. "\n")
end

local function notify(method, params)
  send({ method = method, params = dict(params) })
end

local function request(method, params, cb)
  local id = S.next_id
  S.next_id = id + 1
  S.pending[id] = cb or function() end
  send({ id = id, method = method, params = dict(params) })
end

-- MARK: buffers

local function is_file_buf(buf)
  return api.nvim_buf_is_loaded(buf) and vim.bo[buf].buftype == "" and api.nvim_buf_get_name(buf) ~= ""
end

local function buf_path(buf)
  return realpath(api.nvim_buf_get_name(buf))
end

local function buf_text(buf)
  local lines = api.nvim_buf_get_lines(buf, 0, -1, false)
  local text = table.concat(lines, "\n")
  if (vim.bo[buf].eol or vim.bo[buf].fixeol) and not (#lines == 1 and lines[1] == "" and vim.fn.getfsize(api.nvim_buf_get_name(buf)) == 0) then
    text = text .. "\n"
  end
  return text
end

local function find_buf(path)
  for _, b in ipairs(api.nvim_list_bufs()) do
    if is_file_buf(b) and buf_path(b) == path then
      return b
    end
  end
  local b = vim.fn.bufnr(path)
  if b > 0 and api.nvim_buf_is_loaded(b) then
    return b
  end
  return nil
end

local function abs(path)
  if path:sub(1, 1) == "/" then
    return path
  end
  return S.root .. "/" .. path
end

local function attach(buf)
  if S.attached[buf] then
    return
  end
  S.attached[buf] = true
  api.nvim_buf_attach(buf, false, {
    on_lines = function(_, b, _, first, last, new_last)
      if not S.job then
        return true
      end
      local lines = api.nvim_buf_get_lines(b, first, new_last, false)
      local text = #lines > 0 and (table.concat(lines, "\n") .. "\n") or ""
      -- The last line ends the text without a newline when 'eol' is off.
      if #lines > 0 and new_last == api.nvim_buf_line_count(b) and not vim.bo[b].eol and not vim.bo[b].fixeol then
        text = text:sub(1, -2)
      end
      notify("buffer_changed", {
        path = buf_path(b),
        origin = S.applying or "user",
        dirty = vim.bo[b].modified,
        changes = { { range = { start = { line = first, character = 0 }, ["end"] = { line = last, character = 0 } }, text = text } },
      })
    end,
    on_detach = function(_, b)
      S.attached[b] = nil
    end,
  })
end

local function opened(buf)
  attach(buf)
  return { path = buf_path(buf), text = buf_text(buf), dirty = vim.bo[buf].modified, version = api.nvim_buf_get_changedtick(buf) }
end

local function main_win()
  local cur = api.nvim_get_current_win()
  if api.nvim_win_get_config(cur).relative == "" and vim.bo[api.nvim_win_get_buf(cur)].buftype == "" then
    return cur
  end
  for _, w in ipairs(api.nvim_tabpage_list_wins(0)) do
    if api.nvim_win_get_config(w).relative == "" and vim.bo[api.nvim_win_get_buf(w)].buftype == "" then
      return w
    end
  end
  return cur
end

--- Open (or reload from disk) and bring to front.
local function open_file(path, reload)
  local buf = find_buf(path)
  if not buf then
    buf = vim.fn.bufadd(path)
    vim.bo[buf].buflisted = true
    vim.fn.bufload(buf)
  elseif reload then
    local ok, data = pcall(vim.fn.readfile, path, "b")
    if ok then
      local lines = data
      if #lines > 0 and lines[#lines] == "" then
        table.remove(lines)
      end
      if #lines == 0 then
        lines = { "" }
      end
      S.applying = "disk"
      api.nvim_buf_set_lines(buf, 0, -1, false, lines)
      S.applying = nil
      vim.bo[buf].modified = false
    end
  end
  local win = main_win()
  if api.nvim_win_get_buf(win) ~= buf then
    api.nvim_win_set_buf(win, buf)
  end
  return opened(buf)
end

--- Replace a range (UTF-8 columns) with text.
local function set_text(buf, range, text, origin)
  local n = api.nvim_buf_line_count(buf)
  local sr, sc = range.start.line, range.start.character
  local er, ec = range["end"].line, range["end"].character
  local lines = vim.split(text, "\n", { plain = true })
  local function clamp(r, c)
    if r >= n then
      -- Past the last line: the end of the text (after the final newline).
      return n, 0
    end
    local l = api.nvim_buf_get_lines(buf, r, r + 1, false)[1] or ""
    return r, math.min(c, #l)
  end
  sr, sc = clamp(sr, sc)
  er, ec = clamp(er, ec)
  S.applying = origin
  local ok, err
  -- Neovim keeps a file's final newline as the 'eol' option, not as text.
  -- An edit through the end of the text that leaves it without a final
  -- newline ("x\n" + "d") clears 'eol' (and 'fixeol', which would add it
  -- back), until a later edit ends the text with a newline again.
  local function open_end()
    -- Before the edit, so the change report already sees it.
    if vim.bo[buf].eol then
      vim.b[buf].pair_fixeol = vim.bo[buf].fixeol
      vim.bo[buf].eol = false
      vim.bo[buf].fixeol = false
    end
  end
  if sr == n then
    -- After the final newline: whole lines.
    if lines[#lines] == "" then
      table.remove(lines)
    else
      open_end()
    end
    ok, err = pcall(api.nvim_buf_set_lines, buf, n, n, false, lines)
  elseif er == n then
    local last = api.nvim_buf_get_lines(buf, n - 1, n, false)[1] or ""
    if lines[#lines] == "" then
      table.remove(lines)
    else
      open_end()
    end
    ok, err = pcall(api.nvim_buf_set_text, buf, sr, sc, n - 1, #last, lines)
  else
    ok, err = pcall(api.nvim_buf_set_text, buf, sr, sc, er, ec, lines)
  end
  if ok and not vim.bo[buf].eol then
    -- An open last line that is now empty: the text ends with a newline.
    local m = api.nvim_buf_line_count(buf)
    if m > 1 and (api.nvim_buf_get_lines(buf, m - 1, m, false)[1] or "") == "" and vim.b[buf].pair_fixeol ~= nil then
      ok, err = pcall(api.nvim_buf_set_lines, buf, m - 1, m, false, {})
      vim.bo[buf].eol = true
      vim.bo[buf].fixeol = vim.b[buf].pair_fixeol
      vim.b[buf].pair_fixeol = nil
    end
  end
  S.applying = nil
  if not ok then
    error(err)
  end
end

local function save(buf)
  S.saving = true
  local ok, err = pcall(api.nvim_buf_call, buf, function()
    vim.cmd("silent noautocmd write!")
  end)
  S.saving = false
  if not ok then
    error(err)
  end
  notify("buffer_saved", { path = buf_path(buf), text = buf_text(buf) })
end

-- MARK: rendering

local function narrate_line(text, kind)
  table.insert(S.narrations, { text = text, kind = kind })
  if not S.log_buf or not api.nvim_buf_is_valid(S.log_buf) then
    S.log_buf = api.nvim_create_buf(false, true)
    api.nvim_buf_set_name(S.log_buf, "pair://narration")
    vim.bo[S.log_buf].filetype = "markdown"
  end
  local prefix = ({ say = "pair: ", system = "· ", summary = "✓ " })[kind] or ""
  local lines = vim.split(prefix .. text, "\n", { plain = true })
  api.nvim_buf_set_lines(S.log_buf, -1, -1, false, lines)
  if has_ui() and kind ~= "system" then
    vim.notify(prefix .. text, vim.log.levels.INFO, { title = "pair" })
  end
end

local function clear_cursor()
  if S.cursor_mark then
    pcall(api.nvim_buf_del_extmark, S.cursor_mark[1], ns, S.cursor_mark[2])
    S.cursor_mark = nil
  end
end

local function render_cursor(p)
  clear_cursor()
  if p.path == NIL or p.path == nil then
    S.cursor = NIL
    return
  end
  S.cursor = { path = p.path, pos = p.pos }
  local buf = find_buf(p.path)
  if not buf then
    return
  end
  local line = math.min(p.pos.line, api.nvim_buf_line_count(buf) - 1)
  local l = api.nvim_buf_get_lines(buf, line, line + 1, false)[1] or ""
  local col = math.min(p.pos.character, #l)
  local id = api.nvim_buf_set_extmark(buf, ns, line, col, {
    virt_text = { { "▌", "PairCursor" }, { p.label and (" " .. p.label) or "", "PairCursorLabel" } },
    virt_text_pos = "inline",
    priority = 200,
  })
  S.cursor_mark = { buf, id }
  local win = main_win()
  if api.nvim_win_get_buf(win) == buf then
    pcall(api.nvim_win_set_cursor, win, { line + 1, col })
  end
end

local function render_highlight(p)
  local id = p.id
  for _, m in ipairs(S.hl_marks[id] or {}) do
    pcall(api.nvim_buf_del_extmark, m[1], ns, m[2])
  end
  S.hl_marks[id] = nil
  if p.range == NIL or p.range == nil then
    S.highlights[id] = nil
    return
  end
  S.highlights[id] = p
  local buf = find_buf(p.path)
  if not buf then
    return
  end
  local group = ({ select = "PairSelect", point = "PairPoint", external = "PairExternal" })[p.kind] or "PairSelect"
  local n = api.nvim_buf_line_count(buf)
  local sr = math.min(p.range.start.line, n - 1)
  local er = math.min(p.range["end"].line, n)
  local ec = p.range["end"].character
  if er >= n then
    er, ec = n - 1, #(api.nvim_buf_get_lines(buf, n - 1, n, false)[1] or "")
  end
  local opts = { end_row = er, end_col = ec, hl_group = group, priority = 150 }
  if p.label and p.label ~= NIL then
    opts.virt_text = { { " " .. p.label .. " ", "PairLabel" } }
    opts.virt_text_pos = "eol"
  end
  local ok, mark = pcall(api.nvim_buf_set_extmark, buf, ns, sr, math.min(p.range.start.character, #(api.nvim_buf_get_lines(buf, sr, sr + 1, false)[1] or "")), opts)
  if ok then
    S.hl_marks[id] = { { buf, mark } }
  end
end

-- MARK: commands and outside changes

local function decide(request_id, decision)
  local c = S.commands[request_id]
  if c then
    c.state = "decided"
  end
  notify("command_decision", { request_id = request_id, decision = decision })
end

local function ask_command(p)
  if not has_ui() then
    return
  end
  local choices = { "Run", "Allow for session" }
  local values = { "run", "allow_session" }
  if p.can_allow then
    table.insert(choices, "Allow always (" .. tostring(p.rule) .. ")")
    table.insert(values, "allow_always")
  end
  table.insert(choices, "Skip")
  table.insert(values, "skip")
  vim.ui.select(choices, { prompt = "pair wants to run: " .. p.command }, function(_, idx)
    decide(p.request_id, idx and values[idx] or "skip")
  end)
end

local function term_append(text)
  S.terminal = S.terminal .. text
end

local function run_command(p)
  local c = S.commands[p.request_id] or vim.deepcopy(p)
  c.state = "running"
  S.commands[p.request_id] = c
  term_append("$ " .. p.command .. "\n")
  local cwd = (p.cwd ~= nil and p.cwd ~= NIL) and p.cwd or S.root
  local out = {}
  local function collect(_, data)
    if data then
      for i, d in ipairs(data) do
        if i > 1 then
          table.insert(out, "\n")
        end
        table.insert(out, d)
      end
    end
  end
  local ok, job = pcall(vim.fn.jobstart, { "sh", "-c", p.command }, {
    cwd = cwd,
    stdout_buffered = true,
    stderr_buffered = true,
    on_stdout = collect,
    on_stderr = collect,
    on_exit = function(_, code)
      local text = table.concat(out)
      c.state = "done"
      c.exit_code = code
      term_append(text)
      notify("command_output", { request_id = p.request_id, exit_code = code, output = text })
    end,
  })
  if not ok or job <= 0 then
    c.state = "done"
    notify("command_output", { request_id = p.request_id, exit_code = NIL, output = "couldn't start: " .. tostring(job) })
  end
end

local function external_decide(id, decision)
  notify("external_decision", { id = id, decision = decision })
end

local function show_external(p)
  local e = vim.deepcopy(p)
  e.kind = "show"
  table.insert(S.externals, e)
  if has_ui() then
    vim.schedule(function()
      vim.ui.select({ "Keep", "Revert", "Show instantly" }, {
        prompt = ("%s changed outside pair (%s)"):format(vim.fn.fnamemodify(p.path, ":~:."), p.attribution),
      }, function(_, idx)
        external_decide(p.id, ({ "keep", "revert", "show_instantly" })[idx or 1])
      end)
    end)
  end
end

-- MARK: test hooks (only used when the core runs with test control)

local function state()
  local buffers = {}
  for _, b in ipairs(api.nvim_list_bufs()) do
    if is_file_buf(b) then
      buffers[buf_path(b)] = { text = buf_text(b), dirty = vim.bo[b].modified }
    end
  end
  return {
    editor = "nvim",
    buffers = dict(buffers),
    cursor = S.cursor,
    highlights = dict(S.highlights),
    narrations = S.narrations,
    status = S.status,
    commands = dict(S.commands),
    externals = S.externals,
    terminal = S.terminal,
  }
end

local test = {}

function test.get_state()
  return state()
end

function test.user_edit(p)
  local path = abs(p.path)
  local buf = find_buf(path) or open_file(path, false) and find_buf(path)
  if p.range == nil or p.range == NIL then
    local n = api.nvim_buf_line_count(buf)
    set_text(buf, { start = { line = n, character = 0 }, ["end"] = { line = n, character = 0 } }, p.text, nil)
  else
    set_text(buf, p.range, p.text, nil)
  end
  return { text = buf_text(buf) }
end

function test.user_action(p)
  local a = p.action
  if a == "message" then
    notify("user_message", { text = p.text })
  elseif a == "interrupt" or a == "pause" or a == "resume" then
    notify(a, {})
  elseif a == "turn" then
    notify("turn_change", { turn = p.turn })
  elseif a == "decide" then
    local id = p.request_id
    if not id or id == NIL then
      for k, c in pairs(S.commands) do
        if c.state == "requested" then
          id = k
        end
      end
    end
    if not id then
      error("no command is waiting for a decision")
    end
    decide(id, p.decision)
  elseif a == "external" then
    local id = p.id
    if not id or id == NIL then
      for i = #S.externals, 1, -1 do
        if S.externals[i].kind == "show" then
          id = S.externals[i].id
          break
        end
      end
    end
    if not id then
      error("no outside change is showing")
    end
    external_decide(id, p.decision)
  elseif a == "save" then
    save(find_buf(abs(p.path)))
  elseif a == "open" then
    open_file(abs(p.path), false)
  elseif a == "viewport" then
    notify("viewport_away", { away = p.away == true })
  elseif a == "speed" then
    M.set_wpm(p.wpm)
  else
    error("unknown user action " .. tostring(a))
  end
  return vim.empty_dict()
end

function test.quit()
  vim.defer_fn(function()
    vim.cmd("qa!")
  end, 20)
  return vim.empty_dict()
end

function test.undo(p)
  local buf = find_buf(abs(p.path))
  if not buf then
    error("file not open")
  end
  api.nvim_buf_call(buf, function()
    vim.cmd("silent undo")
  end)
  return { text = buf_text(buf) }
end

-- MARK: dispatch

local handlers = {}

function handlers.open_file(p)
  return open_file(abs(p.path), p.reload == true)
end

function handlers.apply_edit(p)
  local path = abs(p.path)
  local buf = find_buf(path)
  if not buf then
    open_file(path, false)
    buf = find_buf(path)
  end
  if p.undo == "join" then
    api.nvim_buf_call(buf, function()
      pcall(vim.cmd, "undojoin")
    end)
  end
  set_text(buf, p.range, p.text, "agent")
  return { version = api.nvim_buf_get_changedtick(buf) }
end

function handlers.save_files(p)
  for _, path in ipairs(p.paths or { p.path }) do
    local buf = find_buf(abs(path))
    if buf and vim.bo[buf].modified then
      save(buf)
    end
  end
  return vim.empty_dict()
end

local notifications = {
  render_cursor = render_cursor,
  render_highlight = render_highlight,
  narrate = function(p)
    narrate_line(p.text, p.kind)
  end,
  set_status = function(p)
    S.status = p
    vim.cmd.redrawstatus()
  end,
  request_command = function(p)
    local c = vim.deepcopy(p)
    c.state = "requested"
    S.commands[p.request_id] = c
    ask_command(p)
  end,
  command_cancelled = function(p)
    if S.commands[p.request_id] then
      S.commands[p.request_id].state = "cancelled"
    end
  end,
  run_command = run_command,
  show_external = show_external,
}
for _, k in ipairs({ "external_conflict", "external_summary", "external_note", "external_replayed", "external_resolved" }) do
  notifications[k] = function(p)
    local e = vim.deepcopy(p)
    e.kind = k:gsub("^external_", "")
    table.insert(S.externals, e)
    if k == "external_summary" then
      narrate_line(("%d files changed outside pair (%s)"):format(p.count, p.reason), "system")
    elseif k == "external_conflict" and has_ui() then
      vim.notify(("%s changed on disk but has unsaved edits here"):format(vim.fn.fnamemodify(p.path, ":~:.")), vim.log.levels.WARN)
    end
  end
end

local function on_message(msg)
  if msg.method == nil then
    local cb = S.pending[msg.id]
    S.pending[msg.id] = nil
    if cb then
      cb(msg.error == nil, msg.error and msg.error.message or msg.result)
    end
    return
  end
  local p = msg.params
  if p == nil or p == NIL then
    p = {}
  end
  if msg.id ~= nil and msg.id ~= NIL then
    local name = msg.method
    local h = handlers[name] or (name:sub(1, 5) == "test." and test[name:sub(6)])
    if not h then
      local n = notifications[name]
      if n then
        n(p)
      end
      send({ id = msg.id, result = vim.empty_dict() })
      return
    end
    local ok, res = pcall(h, p)
    if ok then
      send({ id = msg.id, result = res })
    else
      send({ id = msg.id, error = { code = -32000, message = tostring(res) } })
    end
  else
    local n = notifications[msg.method]
    if n then
      local ok, err = pcall(n, p)
      if not ok and os.getenv("PAIR_LOG") then
        io.stderr:write("pair.nvim: " .. msg.method .. ": " .. tostring(err) .. "\n")
      end
    end
  end
end

local function on_stdout(_, data)
  if not data then
    return
  end
  data[1] = S.partial .. data[1]
  S.partial = table.remove(data)
  for _, line in ipairs(data) do
    if line ~= "" then
      local ok, msg = pcall(vim.json.decode, line)
      if ok and type(msg) == "table" then
        on_message(msg)
      end
    end
  end
end

-- MARK: public

local function settings()
  local s = vim.deepcopy(M.config.settings or {})
  local env = os.getenv("PAIR_SETTINGS")
  if env and env ~= "" then
    local ok, t = pcall(vim.json.decode, env)
    if ok and type(t) == "table" then
      s = vim.tbl_extend("force", s, t)
    end
  end
  return dict(s)
end

--- Where `pair setup` (or an agent's `pair mcp`) said the binary is.
function M.remembered_bin()
  local dir = os.getenv("PAIR_STATE_DIR") or (vim.uv.os_homedir() .. "/.ai-pair")
  local f = io.open(dir .. "/bin", "r")
  if not f then
    return nil
  end
  local p = vim.trim(f:read("*a") or "")
  f:close()
  if p ~= "" and vim.fn.executable(p) == 1 then
    return p
  end
  return nil
end

function M.setup(opts)
  M.config = vim.tbl_deep_extend("force", M.config, opts or {})
end

function M.start(opts)
  if S.job then
    return
  end
  if opts then
    M.setup(opts)
  end
  S.root = realpath(vim.fn.getcwd())
  local bin = M.config.bin or os.getenv("PAIR_BIN") or M.remembered_bin() or "pair"
  S.partial = ""
  local job = vim.fn.jobstart({ bin, "core", "--root", S.root }, {
    on_stdout = on_stdout,
    on_stderr = function(_, data)
      if os.getenv("PAIR_LOG") and data then
        io.stderr:write(table.concat(data, "\n"))
      end
    end,
    on_exit = function(_, code)
      S.job = nil
      clear_cursor()
      if code ~= 0 and has_ui() then
        vim.notify("pair core exited (" .. code .. ")", vim.log.levels.WARN)
      end
    end,
    stdin = "pipe",
  })
  if job <= 0 then
    vim.notify("pair: couldn't start `" .. bin .. " core`", vim.log.levels.ERROR)
    return
  end
  S.job = job
  local buffers = {}
  for _, b in ipairs(api.nvim_list_bufs()) do
    if is_file_buf(b) then
      table.insert(buffers, opened(b))
    end
  end
  request("initialize", {
    protocol = "pair.editor/1",
    editor = "nvim",
    root = S.root,
    position_encoding = "utf-8",
    buffers = buffers,
    settings = settings(),
  })
  local group = api.nvim_create_augroup("pair", { clear = true })
  api.nvim_create_autocmd({ "BufReadPost", "BufNewFile" }, {
    group = group,
    callback = function(ev)
      if is_file_buf(ev.buf) and not S.attached[ev.buf] then
        notify("buffer_opened", opened(ev.buf))
      end
    end,
  })
  api.nvim_create_autocmd("BufWritePost", {
    group = group,
    callback = function(ev)
      if not S.saving and is_file_buf(ev.buf) then
        notify("buffer_saved", { path = buf_path(ev.buf), text = buf_text(ev.buf) })
      end
    end,
  })
  api.nvim_create_autocmd("BufDelete", {
    group = group,
    callback = function(ev)
      if S.attached[ev.buf] then
        notify("buffer_closed", { path = buf_path(ev.buf) })
      end
    end,
  })
  api.nvim_create_autocmd("VimLeavePre", { group = group, callback = M.stop })
end

function M.stop()
  if S.job then
    vim.fn.jobstop(S.job)
    S.job = nil
  end
  clear_cursor()
  api.nvim_buf_clear_namespace(0, ns, 0, -1)
end

function M.message(text)
  notify("user_message", { text = text })
end

function M.interrupt()
  notify("interrupt", {})
end

function M.pause()
  notify("pause", {})
end

M.wpm_presets = { 50, 100, 150, 200, 300 }

--- Set the typing speed in words a minute; nil or 0 lets the agent choose.
function M.set_wpm(wpm)
  wpm = tonumber(wpm)
  if wpm and wpm <= 0 then
    wpm = nil
  end
  M.config.settings = M.config.settings or {}
  M.config.settings.wpm = wpm
  notify("set_speed", { wpm = wpm or NIL })
end

--- `:PairSpeed [wpm]`: set the speed, or pick it from a menu.
function M.speed(arg)
  if arg and arg ~= "" then
    if arg == "default" then
      return M.set_wpm(nil)
    end
    local n = tonumber((arg:gsub("%s*wpm$", "")))
    if not n or n <= 0 then
      return vim.notify("pair: give a typing speed in words a minute, e.g. :PairSpeed 120", vim.log.levels.ERROR)
    end
    return M.set_wpm(n)
  end
  local items = {}
  for _, w in ipairs(M.wpm_presets) do
    items[#items + 1] = w .. " WPM"
  end
  items[#items + 1] = "Custom…"
  items[#items + 1] = "Default (let the agent choose)"
  local now = type(S.status) == "table" and S.status.wpm or nil
  vim.ui.select(items, { prompt = "pair typing speed" .. (now and (" (now " .. now .. " WPM)") or "") }, function(choice, idx)
    if not choice then
      return
    end
    if idx <= #M.wpm_presets then
      M.set_wpm(M.wpm_presets[idx])
    elseif choice == "Custom…" then
      vim.ui.input({ prompt = "Words a minute: " }, function(v)
        if v and v ~= "" then
          M.speed(v)
        end
      end)
    else
      M.set_wpm(nil)
    end
  end)
end

function M.resume()
  notify("resume", {})
end

function M.turn(who)
  notify("turn_change", { turn = who })
end

function M.show_narration()
  if S.log_buf and api.nvim_buf_is_valid(S.log_buf) then
    vim.cmd("botright split | buffer " .. S.log_buf)
  end
end

--- For the statusline: `%{v:lua.require'pair'.statusline()}`.
function M.statusline()
  local s = S.status
  if s == NIL or type(s) ~= "table" or s.session == NIL then
    return ""
  end
  local wpm = (s.wpm and s.wpm ~= NIL) and (" · %d WPM"):format(s.wpm) or ""
  return ("pair: %s%s%s"):format(s.state or "", s.turn == "user" and " (your turn)" or "", wpm)
end

return M
