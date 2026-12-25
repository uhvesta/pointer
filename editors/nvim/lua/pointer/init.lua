-- pointer.nvim: Cursor-Tab-style Next Edit Prediction & Cross-File Intent Inference for Neovim.
local rpc = require("pointer.rpc")
local ui = require("pointer.ui")
local names = require("pointer.names")
local goal = require("pointer.goal")
local chat = require("pointer.chat")
local project = require("pointer.project")

local M = {}

local config = {
  -- The daemon to start. By default the one built in the same checkout, or else `pointerd` on your PATH.
  cmd = nil,
  backend = nil,
  -- The model to work out the goal with. By default the one that writes the suggestions.
  chat_backend = nil,
  config_path = nil,
  calibrator_path = nil,
  -- Ask the model only once no key came for this long. Suggestions that need no model, because
  -- they still fit what you typed, show up at once.
  debounce_ms = 30,
  auto_trigger = true,
  -- File names, as patterns, whose text is never sent to a model.
  disabled_files = { ".env*", "*.env", "*.pem", "*.key", "*.p12", "*.pfx", "id_rsa*", "id_ed25519*", "credentials*" },
  disabled_filetypes = {},
  respect_pum = true,
  keymaps = {
    accept_or_jump = "<Tab>",
    accept_word = "<M-Right>",
    accept_line = "<M-Down>",
    dismiss = "<C-]>",
    trigger = "<M-\\>",
  },
}

local enabled = true
local active_backend_name = "pointer"
local available_backends = {}
-- With every model of every provider, once those were asked.
local offered_backends = {}
-- The open project's own settings, while the user has not agreed to them.
local untrusted_config = nil
local told_of_config = {}
local active_prediction = nil
local active_bufnr = nil
-- Set while the buffer has changed and no answer for the new text has come. What is on screen then
-- was made for other text, so <Tab> must not apply it.
local outdated = false
local tidy_timer = nil
local errors_timer = nil
local last_edit_at = 0
-- Set while the next step is on its way after an accept that is known to have one, and to
-- "wanted" when <Tab> was pressed in the meantime.
local next_step = nil
local applying_edit = false
local buf_versions = {}
local last_synced_tick = {}
local in_flight_req_id = nil
local last_problem = nil
-- The buffer with a note in it that says so.
local being_written = nil

local function buf_uri(bufnr)
  local name = vim.api.nvim_buf_get_name(bufnr)
  if name == "" then
    return "untitled://" .. tostring(bufnr)
  end
  return project.uri(name)
end

-- Real, editable text that may leave the computer.
local function is_tracked(bufnr)
  if vim.bo[bufnr].buftype ~= "" then return false end
  local name = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(bufnr), ":t")
  for _, pattern in ipairs(config.disabled_files) do
    if name:lower():match("^" .. vim.pesc(pattern:lower()):gsub("%%%*", ".*") .. "$") then return false end
  end
  return true
end

function M.daemon_command()
  if config.cmd then return config.cmd end
  local here = debug.getinfo(1, "S").source:sub(2)
  local checkout = vim.fn.fnamemodify(here, ":p:h:h:h:h:h")
  for _, build in ipairs({ "release", "debug" }) do
    local path = checkout .. "/target/" .. build .. "/pointerd"
    if vim.fn.executable(path) == 1 then return { path, "--stdio" } end
  end
  return { "pointerd", "--stdio" }
end

local function buf_text(bufnr)
  return table.concat(vim.api.nvim_buf_get_lines(bufnr, 0, -1, false), "\n")
end

-- Returns 0-indexed (line, Unicode char column) matching pointer_core::Position.
local function cursor_pos(bufnr)
  bufnr = bufnr or vim.api.nvim_get_current_buf()
  local pos = vim.api.nvim_win_get_cursor(0)
  local line0 = math.max(0, pos[1] - 1)
  local char_col = ui.byte_to_char_col(bufnr, line0, pos[2])
  return { line = line0, column = char_col }
end

local function sync_diagnostics(bufnr)
  if not vim.api.nvim_buf_is_valid(bufnr) or not is_tracked(bufnr) then return end
  local raw = vim.diagnostic.get(bufnr)
  local severity_map = {
    [vim.diagnostic.severity.ERROR] = "error",
    [vim.diagnostic.severity.WARN] = "warning",
    [vim.diagnostic.severity.INFO] = "information",
    [vim.diagnostic.severity.HINT] = "hint",
  }
  local out = {}
  for _, d in ipairs(raw) do
    local end_lnum = d.end_lnum or d.lnum
    table.insert(out, {
      range = {
        start = { line = d.lnum, column = ui.byte_to_char_col(bufnr, d.lnum, d.col) },
        ["end"] = { line = end_lnum, column = ui.byte_to_char_col(bufnr, end_lnum, d.end_col or d.col) },
      },
      severity = severity_map[d.severity] or "warning",
      message = d.message,
      code = d.code and tostring(d.code) or nil,
    })
  end
  rpc.notify("pointer/didUpdateDiagnostics", {
    uri = buf_uri(bufnr),
    diagnostics = out,
  })
end

local function clear_note()
  if being_written then ui.clear(being_written) end
  being_written = nil
end

local function is_blank(bufnr)
  return not buf_text(bufnr):find("%S")
end

-- A whole file takes a model several seconds. Say what is going on, unless it is there at once.
local function say_if_writing(bufnr, id)
  if not (goal.text() or vim.b[bufnr].pointer_made) or not is_blank(bufnr) then return end
  vim.defer_fn(function()
    if in_flight_req_id ~= id or not vim.api.nvim_buf_is_valid(bufnr) or not is_blank(bufnr) then return end
    ui.say(bufnr, 0, "Pointer is writing " .. vim.fn.fnamemodify(vim.api.nvim_buf_get_name(bufnr), ":t") .. "…")
    being_written = bufnr
  end, 300)
end

local function clear_active(outcome)
  outdated = false
  if active_prediction and active_prediction.id and outcome then
    rpc.notify("pointer/feedback", { id = active_prediction.id, outcome = outcome })
  end
  active_prediction = nil
  if active_bufnr then
    ui.clear(active_bufnr)
    active_bufnr = nil
  end
end

function M.dismiss()
  clear_active("rejected")
end

function M.toggle()
  enabled = not enabled
  clear_active()
  vim.notify("[pointer.nvim] suggestions are " .. (enabled and "on" or "off"), vim.log.levels.INFO)
end

function M.statusline()
  if not enabled then
    return "⚡ pointer [off]"
  end
  return "⚡ " .. active_backend_name
end

-- Someone who asks for a suggestion gets an answer, even when there is none.
local function answer(kind, text)
  if kind == "explicit" or kind == "missing" then vim.notify("[pointer.nvim] " .. text, vim.log.levels.INFO) end
end

function M.trigger(kind)
  if not enabled then return answer(kind, "Suggestions are off. :PointerToggle turns them on.") end
  if not rpc.is_running() then return answer(kind, "pointerd isn't running. See :checkhealth pointer") end
  local bufnr = vim.api.nvim_get_current_buf()
  if not is_tracked(bufnr) then return answer(kind, "This file is never sent to a model. See `disabled_files`.") end
  local filetype = vim.bo[bufnr].filetype
  if vim.tbl_contains(config.disabled_filetypes, filetype) then
    return answer(kind, "Suggestions are off for " .. filetype .. ".")
  end

  if in_flight_req_id then
    rpc.notify("$/cancelRequest", { id = in_flight_req_id })
    in_flight_req_id = nil
  end

  project.enter_project_of(bufnr)
  local uri = buf_uri(bufnr)
  local pos = cursor_pos(bufnr)
  -- In Normal mode the cursor can't go behind the last character, so there it is at the end.
  local line = vim.api.nvim_get_current_line()
  local length = ui.byte_to_char_col(bufnr, pos.line, #line)
  if vim.api.nvim_get_mode().mode == "n" and pos.column + 1 == length then pos.column = length end
  local my_id
  my_id = rpc.request("pointer/predict", {
    uri = uri,
    position = pos,
    trigger = kind or "automatic",
    debounce_ms = config.debounce_ms,
  }, function(err, pred)
    -- A newer request, or a cancel, means that nobody waits for this answer.
    if in_flight_req_id ~= my_id then return end
    in_flight_req_id = nil
    clear_note()
    local is_wanted = next_step == "wanted"
    next_step = nil
    if err then
      -- Say it once, not on every key.
      local problem = type(err.data) == "table" and err.data.problem or err.message
      if problem ~= last_problem then
        last_problem = problem
        vim.notify("[pointer.nvim] " .. tostring(problem) .. " See :checkhealth pointer", vim.log.levels.WARN)
      end
      return
    end
    last_problem = nil
    if type(pred) ~= "table" or type(pred.action) ~= "table" then return end
    if not vim.api.nvim_buf_is_valid(bufnr) then return end
    if bufnr ~= vim.api.nvim_get_current_buf() then return end
    -- Discard stale non-cached responses if the buffer moved ahead without rebasing.
    local cur_ver = buf_versions[bufnr] or 1
    if not pred.from_cache and (pred.document_version or 0) > 0 and pred.document_version < cur_ver then
      return
    end
    outdated = false
    if pred.action.kind == "keep" then
      -- An edit stays, but nothing is left of the reason for a jump.
      if kind == "diagnostics" and not (active_prediction and active_prediction.action.kind == "jump") then return end
      active_prediction = nil
      ui.clear(bufnr)
      return answer(kind, kind == "missing" and "Everything that your open files use is there." or "No suggestion here.")
    end
    active_prediction = pred
    active_bufnr = bufnr
    ui.render_prediction(bufnr, pred)
    if is_wanted or (kind == "missing" and pred.action.kind == "jump") then M.accept_or_jump() end
  end)
  in_flight_req_id = my_id
  say_if_writing(bufnr, my_id)
end

-- Leave the ghost text up for a moment after a key, so that it doesn't flicker when it still fits.
local function mark_outdated(bufnr)
  clear_note()
  if not active_prediction then return end
  outdated = true
  tidy_timer = tidy_timer or (vim.uv or vim.loop).new_timer()
  tidy_timer:stop()
  tidy_timer:start(50, 0, vim.schedule_wrap(function()
    if not outdated then return end
    outdated = false
    active_prediction = nil
    ui.clear(bufnr)
  end))
end

-- Errors arrive well after the last key and the answer to it. When there was nothing to suggest,
-- they may show where to go next, or a better place than the one on offer.
local function errors_changed()
  local since_edit = (vim.uv or vim.loop).now() - last_edit_at
  if last_edit_at == 0 or since_edit > 30000 or not config.auto_trigger then return end
  errors_timer = errors_timer or (vim.uv or vim.loop).new_timer()
  errors_timer:stop()
  errors_timer:start(math.max(200, 600 - since_edit), 0, vim.schedule_wrap(function()
    if in_flight_req_id then return errors_changed() end
    local mode = vim.api.nvim_get_mode().mode
    local shows_edit = active_prediction and active_prediction.action.kind ~= "jump"
    if not shows_edit and (mode == "n" or mode == "i") then M.trigger("diagnostics") end
  end))
end

-- A file with nothing in it is there to be written, and the goal says what for.
local function write_first_draft()
  if not config.auto_trigger then return end
  local bufnr = vim.api.nvim_get_current_buf()
  if not is_tracked(bufnr) or vim.api.nvim_buf_get_name(bufnr) == "" or not is_blank(bufnr) then return end
  -- The goal comes with the project, and then this is called again.
  project.enter_project_of(bufnr)
  if goal.text() then M.trigger("automatic") end
end

-- The daemon knows the project now.
local function take_project(err, res)
  if err or type(res) ~= "table" then return end
  goal.take(res.goal)
  active_backend_name = res.active_backend or active_backend_name
  available_backends = res.available_backends or available_backends
  untrusted_config = type(res.untrusted_config) == "table" and res.untrusted_config or nil
  if untrusted_config and not told_of_config[untrusted_config.path] then
    told_of_config[untrusted_config.path] = true
    vim.notify(
      "[pointer.nvim] This project has its own settings, which are not in use. They can:\n  "
        .. table.concat(untrusted_config.effects, "\n  ")
        .. "\nTo use them, run :PointerTrust",
      vim.log.levels.WARN
    )
  end
end

-- Say what you are working on, or without `text` see it and change it.
function M.goal(text)
  if not rpc.is_running() then return answer("explicit", "pointerd isn't running. See :checkhealth pointer") end
  project.enter_project_of(vim.api.nvim_get_current_buf())
  if text then return goal.set(text, write_first_draft) end
  goal.open(write_first_draft)
end

-- Work the goal out with a model. `said` is a first message.
function M.chat(said)
  if not rpc.is_running() then return answer("explicit", "pointerd isn't running. See :checkhealth pointer") end
  project.enter_project_of(vim.api.nvim_get_current_buf())
  chat.open(said, function() return config.chat_backend end, write_first_draft)
end

function M.has_prediction()
  return not outdated and active_prediction ~= nil and active_prediction.action ~= nil and active_prediction.action.kind ~= "keep"
end

local function apply_edits_utf8(bufnr, edits)
  local sorted = vim.deepcopy(edits)
  table.sort(sorted, function(a, b)
    if a.range.start.line ~= b.range.start.line then
      return a.range.start.line > b.range.start.line
    end
    return a.range.start.column > b.range.start.column
  end)
  applying_edit = true
  -- Undo takes back the suggestion alone, not what was typed before and after it.
  local function new_undo_step() vim.bo[bufnr].undolevels = vim.bo[bufnr].undolevels end
  new_undo_step()
  local ok, err = pcall(function()
    local next_cursor = nil
    for _, edit in ipairs(sorted) do
      local lines = vim.split(edit.new_text or "", "\n", { plain = true })
      local s_line = edit.range.start.line
      local e_line = edit.range["end"].line
      local s_byte = ui.char_to_byte_col(bufnr, s_line, edit.range.start.column or 0)
      local e_byte = ui.char_to_byte_col(bufnr, e_line, edit.range["end"].column or 0)
      if #sorted == 1
        and s_line == e_line
        and (edit.range.start.column or 0) == (edit.range["end"].column or 0)
        and bufnr == vim.api.nvim_get_current_buf()
      then
        if #lines == 1 then
          next_cursor = { s_line + 1, s_byte + #lines[1] }
        else
          next_cursor = { s_line + #lines, #lines[#lines] }
        end
      end
      vim.api.nvim_buf_set_text(bufnr, s_line, s_byte, e_line, e_byte, lines)
    end
    if next_cursor then
      pcall(vim.api.nvim_win_set_cursor, 0, next_cursor)
    end
  end)
  new_undo_step()
  applying_edit = false
  if ok then
    buf_versions[bufnr] = (buf_versions[bufnr] or 1) + 1
    last_synced_tick[bufnr] = vim.api.nvim_buf_get_changedtick(bufnr)
    rpc.notify("pointer/didChange", {
      uri = buf_uri(bufnr),
      text = buf_text(bufnr),
      version = buf_versions[bufnr],
      cursor = cursor_pos(bufnr),
    })
  else
    vim.notify("[pointer.nvim] failed applying edit: " .. tostring(err), vim.log.levels.ERROR)
  end
  return ok
end

function M.accept_or_jump()
  if not M.has_prediction() then
    -- A quick second <Tab> is meant for the next step, and must not type a tab.
    if next_step then next_step = "wanted" end
    return next_step ~= nil
  end
  local pred = active_prediction
  local bufnr = active_bufnr or vim.api.nvim_get_current_buf()
  active_prediction = nil
  active_bufnr = nil
  ui.clear(bufnr)

  local action = pred.action
  if action.kind == "edit" and action.edits then
    if not apply_edits_utf8(bufnr, action.edits) then
      return false
    end
    rpc.notify("pointer/feedback", { id = pred.id, outcome = "accepted" })
    next_step = (action.next_jump or pred.has_more) and "coming" or nil
    vim.schedule(function()
      if vim.api.nvim_get_current_buf() == bufnr then
        M.trigger("after_accept")
      end
      if not in_flight_req_id then next_step = nil end
    end)
    return true
  elseif action.kind == "jump" and action.target then
    local target = action.target
    local current_uri = buf_uri(bufnr)
    vim.cmd("normal! m'") -- so that <C-o> comes back
    if target.uri ~= current_uri then
      vim.cmd.edit(vim.fn.fnameescape(project.path(target.uri)))
    end
    if target.is_new then
      vim.b.pointer_made = true
      -- Nothing is on disk until they write the buffer, and then its folder has to be there.
      vim.api.nvim_create_autocmd("BufWritePre", {
        buffer = vim.api.nvim_get_current_buf(),
        once = true,
        callback = function(ev) vim.fn.mkdir(vim.fn.fnamemodify(ev.match, ":p:h"), "p") end,
      })
    end
    local cur_buf = vim.api.nvim_get_current_buf()
    local target_line0 = math.max(0, math.min((target.position.line or 0), vim.api.nvim_buf_line_count(cur_buf) - 1))
    local target_byte = ui.char_to_byte_col(cur_buf, target_line0, target.position.column or 0)
    pcall(vim.api.nvim_win_set_cursor, 0, { target_line0 + 1, target_byte })
    rpc.notify("pointer/feedback", { id = pred.id, outcome = "accepted" })
    vim.schedule(function()
      if vim.api.nvim_get_current_buf() == cur_buf then
        M.trigger("automatic")
      end
    end)
    return true
  end
  return false
end

function M.accept_partial(granularity)
  if not M.has_prediction() then
    return false
  end
  local pred = active_prediction
  local bufnr = active_bufnr or vim.api.nvim_get_current_buf()
  local tick = vim.api.nvim_buf_get_changedtick(bufnr)
  rpc.request("pointer/partialAccept", {
    id = pred.id,
    granularity = granularity or "word",
  }, function(err, res)
    if err or type(res) ~= "table" or type(res.accepted_edit) ~= "table" then return end
    if not vim.api.nvim_buf_is_valid(bufnr) then return end
    -- The user typed something else in the meantime.
    if vim.api.nvim_buf_get_changedtick(bufnr) ~= tick then return end
    if not apply_edits_utf8(bufnr, { res.accepted_edit }) then return end
    if type(res.remaining_prediction) == "table" then
      active_prediction = res.remaining_prediction
      active_bufnr = bufnr
      ui.render_prediction(bufnr, active_prediction)
    else
      active_prediction = nil
      active_bufnr = nil
      ui.clear(bufnr)
      if vim.api.nvim_get_current_buf() == bufnr then
        M.trigger("after_accept")
      end
    end
  end)
  return true
end

function M.configure(patch, cb)
  rpc.request("pointer/configure", patch, function(err, res)
    if cb then
      cb(err, res)
    elseif not err then
      vim.notify("[pointer.nvim] updated tuning config", vim.log.levels.INFO)
    end
  end)
end

function M.export_trajectories(path, cb)
  rpc.request("pointer/exportTrajectories", { path = path }, function(err, res)
    if cb then
      cb(err, res)
    elseif not err then
      vim.notify(string.format("[pointer.nvim] exported %d trajectories to %s", res.exported or 0, res.path), vim.log.levels.INFO)
    end
  end)
end

function M.doctor(cb)
  rpc.request("pointer/doctor", {}, function(err, res)
    if cb then
      cb(err, res)
      return
    end
    if err then
      vim.notify("[pointer.nvim] doctor error: " .. tostring(err.message), vim.log.levels.ERROR)
      return
    end
    local lines = { "[pointer.nvim] Doctor (" .. tostring(res.active_backend) .. "):" }
    for _, b in ipairs(res.backends or {}) do
      local tag = b.ready and "OK" or "WARN"
      table.insert(lines, string.format("  [%s] %s (%s): %s", tag, b.name, b.kind, b.detail))
    end
    vim.notify(table.concat(lines, "\n"), vim.log.levels.INFO)
  end)
end

function M.stats(cb)
  rpc.request("pointer/telemetry", {}, function(err, res)
    if cb then
      cb(err, res)
      return
    end
    if err then
      vim.notify("[pointer.nvim] stats error: " .. tostring(err.message), vim.log.levels.ERROR)
      return
    end
    vim.notify(
      string.format(
        "[pointer.nvim] backend=%s preds=%d cache=%d prefetch=%d cancelled=%d p50=%dms p95=%dms accept=%.0f%%",
        res.active_backend or "?",
        res.total_predictions or 0,
        res.speculative_cache_hits or 0,
        res.prefetch_hits or 0,
        res.cancelled_requests or 0,
        res.p50_latency_ms or 0,
        res.p95_latency_ms or 0,
        (res.accept_rate or 0) * 100
      ),
      vim.log.levels.INFO
    )
  end)
end

-- Choose among every model of every provider that can be used now, and call `done` with its name.
-- The daemon asks the providers, which takes a moment. `chat` leaves out models that only complete.
local function choose_model(prompt, chat, done)
  local note = vim.defer_fn(function() vim.notify("[pointer.nvim] Looking for all the models that you can use…") end, 300)
  rpc.request("pointer/models", {}, function(_, res)
    if not note:is_closing() then note:close() end
    local items, listed, problems = {}, {}, {}
    for _, provider in ipairs(type(res) == "table" and res.providers or {}) do
      for _, model in ipairs(provider.models) do
        listed[model.backend] = true
        if model.can_chat or not chat then
          table.insert(items, { backend = model.backend, label = model.label .. " · " .. provider.label .. (model.note and " · " .. model.note or "") })
        end
      end
      if type(provider.problem) == "string" then table.insert(problems, provider.label .. ": " .. provider.problem) end
    end
    local own = {}
    for _, name in ipairs(available_backends) do
      if not listed[name] and name ~= "mock" then table.insert(own, { backend = name, label = name }) end
    end
    vim.list_extend(own, items)
    offered_backends = vim.tbl_map(function(item) return item.backend end, own)
    if #problems > 0 then vim.notify("[pointer.nvim] " .. table.concat(problems, "\n"), vim.log.levels.WARN) end
    vim.ui.select(own, { prompt = prompt, format_item = function(item) return item.label end }, function(item)
      if item then done(item.backend) end
    end)
  end)
end

function M.switch_backend(name)
  rpc.request("pointer/switchBackend", { name = name }, function(err, res)
    if err then
      vim.notify("[pointer.nvim] " .. tostring(err.message), vim.log.levels.ERROR)
    else
      active_backend_name = res.active_backend or name
      available_backends = res.available_backends or available_backends
      vim.notify(
        string.format('[pointer.nvim] active backend: %s. To keep it, put backend = "%s" in your setup()', active_backend_name, active_backend_name),
        vim.log.levels.INFO
      )
    end
  end)
end

-- Follow the open project's `.pointer.json`, as it was when the notice about it was shown.
function M.trust_project()
  local path = untrusted_config and untrusted_config.path
  rpc.request("pointer/trustConfig", { path = path, backend = config.backend }, function(err, res)
    if err then
      vim.notify("[pointer.nvim] " .. tostring(err.message), vim.log.levels.ERROR)
      return
    end
    active_backend_name = res.active_backend or active_backend_name
    available_backends = res.available_backends or available_backends
    vim.notify("[pointer.nvim] active backend: " .. active_backend_name, vim.log.levels.INFO)
  end)
end

function M.status()
  rpc.request("pointer/status", {}, function(err, res)
    if err then
      vim.notify("[pointer.nvim] " .. tostring(err.message), vim.log.levels.ERROR)
      return
    end
    local s = res.status
    active_backend_name = s.active_backend or active_backend_name
    available_backends = res.available_backends or available_backends
    vim.notify(
      string.format(
        "[pointer.nvim] backend=%s docs=%d indexed=%d history=%d accept=%.0f%% (%d/%d) available=[%s]",
        s.active_backend,
        s.open_documents,
        s.indexed_files or 0,
        s.history_hunks,
        (s.accept_rate or 0) * 100,
        s.accepted_count or 0,
        (s.accepted_count or 0) + (s.rejected_count or 0),
        table.concat(res.available_backends or {}, ", ")
      ),
      vim.log.levels.INFO
    )
  end)
end

local function parse_tune_arg(raw)
  local ok, decoded = pcall(vim.json.decode, raw)
  if ok and type(decoded) == "table" then
    return decoded
  end
  local patch = {}
  for k, v in raw:gmatch("([%w_]+)=([%w%.-]+)") do
    if v == "true" then
      patch[k] = true
    elseif v == "false" then
      patch[k] = false
    else
      patch[k] = tonumber(v) or v
    end
  end
  return patch
end

function M.setup(opts)
  config = vim.tbl_deep_extend("force", config, opts or {})

  rpc.start(M.daemon_command(), function()
    local name = vim.api.nvim_buf_get_name(0)
    if name == "" then name = vim.fn.argv(0) end
    if name == "" or vim.fn.isdirectory(name) == 1 then name = (name == "" and vim.fn.getcwd() or name) .. "/any" end
    project.root = project.root_of(name)
    project.backend = config.backend
    project.entered = function(err, res)
      clear_active("ignored")
      take_project(err, res)
      write_first_draft()
    end
    rpc.request("pointer/initialize", {
      workspace_root = project.root,
      ignored_files = config.disabled_files,
      config_path = config.config_path,
      calibrator_path = config.calibrator_path,
      backend = config.backend,
    }, take_project)
  end)

  local group = vim.api.nvim_create_augroup("PointerNEP", { clear = true })

  vim.api.nvim_create_autocmd({ "BufReadPost", "BufEnter" }, {
    group = group,
    callback = function(ev)
      if not is_tracked(ev.buf) then return end
      if active_bufnr and active_bufnr ~= ev.buf then
        clear_active("ignored")
      end
      vim.schedule(write_first_draft)
      -- Opening it again would make the daemon forget where the cursor and the errors are.
      local tick = vim.api.nvim_buf_get_changedtick(ev.buf)
      if buf_versions[ev.buf] and last_synced_tick[ev.buf] == tick then return end
      buf_versions[ev.buf] = (buf_versions[ev.buf] or 0) + 1
      last_synced_tick[ev.buf] = tick
      rpc.notify("pointer/didOpen", {
        uri = buf_uri(ev.buf),
        language_id = vim.bo[ev.buf].filetype or "plaintext",
        text = buf_text(ev.buf),
        version = buf_versions[ev.buf],
      })
      sync_diagnostics(ev.buf)
    end,
  })

  vim.api.nvim_create_autocmd({ "TextChangedI", "TextChanged" }, {
    group = group,
    callback = function(ev)
      if not is_tracked(ev.buf) then return end
      local tick = vim.api.nvim_buf_get_changedtick(ev.buf)
      if last_synced_tick[ev.buf] == tick then return end
      last_synced_tick[ev.buf] = tick
      buf_versions[ev.buf] = (buf_versions[ev.buf] or 1) + 1
      project.enter_project_of(ev.buf)
      if in_flight_req_id and not applying_edit then
        rpc.notify("$/cancelRequest", { id = in_flight_req_id })
        in_flight_req_id = nil
      end
      rpc.notify("pointer/didChange", {
        uri = buf_uri(ev.buf),
        text = buf_text(ev.buf),
        version = buf_versions[ev.buf],
        cursor = cursor_pos(ev.buf),
      })
      names.look_up_soon(ev.buf, cursor_pos(ev.buf))
      if not applying_edit then
        next_step = nil
        last_edit_at = (vim.uv or vim.loop).now()
        mark_outdated(ev.buf)
        if config.auto_trigger then
          M.trigger("automatic")
        end
      end
    end,
  })

  vim.api.nvim_create_autocmd("CursorMoved", {
    group = group,
    callback = function(ev)
      if not is_tracked(ev.buf) then return end
      local pos = cursor_pos(ev.buf)
      rpc.notify("pointer/didMoveCursor", {
        uri = buf_uri(ev.buf),
        position = pos,
      })
      names.look_up_soon(ev.buf, pos)
      -- Distinguish ignoring a suggestion by moving away in Normal mode vs explicit reject.
      if active_prediction
        and active_bufnr == ev.buf
        and active_prediction.action
        and active_prediction.action.kind == "edit"
        and active_prediction.action.edits
        and active_prediction.action.edits[1]
      then
        local edit_line = active_prediction.action.edits[1].range.start.line
        if math.abs(pos.line - edit_line) > 3 then
          clear_active("ignored")
        end
      end
    end,
  })

  vim.api.nvim_create_autocmd("TextYankPost", {
    group = group,
    callback = function(ev)
      if not is_tracked(ev.buf) then return end
      local contents = vim.v.event and vim.v.event.regcontents or {}
      local text = table.concat(contents, "\n")
      if text ~= "" then
        rpc.notify("pointer/didYank", {
          uri = buf_uri(ev.buf),
          text = text,
        })
      end
    end,
  })

  vim.api.nvim_create_autocmd("WinScrolled", {
    group = group,
    callback = function(ev)
      if not is_tracked(ev.buf) then return end
      local top = math.max(0, vim.fn.line("w0") - 1)
      local bot = vim.fn.line("w$")
      rpc.notify("pointer/didView", {
        uri = buf_uri(ev.buf),
        start_line = top,
        end_line = bot,
      })
    end,
  })

  vim.api.nvim_create_autocmd("DiagnosticChanged", {
    group = group,
    callback = function(ev)
      sync_diagnostics(ev.buf)
      errors_changed()
    end,
  })

  vim.api.nvim_create_autocmd("BufWritePost", {
    group = group,
    callback = function(ev)
      if not is_tracked(ev.buf) then return end
      rpc.notify("pointer/didSave", { uri = buf_uri(ev.buf) })
      errors_changed()
    end,
  })

  vim.api.nvim_create_autocmd("BufDelete", {
    group = group,
    callback = function(ev)
      rpc.notify("pointer/didClose", { uri = buf_uri(ev.buf) })
      buf_versions[ev.buf] = nil
      last_synced_tick[ev.buf] = nil
    end,
  })

  if config.keymaps.accept_or_jump then
    vim.keymap.set({ "i", "n" }, config.keymaps.accept_or_jump, function()
      local is_jump = active_prediction and active_prediction.action and active_prediction.action.kind == "jump"
      if config.respect_pum and vim.fn.pumvisible() == 1 and not is_jump then
        return config.keymaps.accept_or_jump
      end
      if M.has_prediction() or next_step then
        -- Neovim allows no changes to the text while it works out what an `expr` mapping stands for.
        return '<Cmd>lua require("pointer").accept_or_jump()<CR>'
      end
      return config.keymaps.accept_or_jump
    end, { expr = true, silent = true, desc = "Pointer: Accept edit or jump" })
  end

  if config.keymaps.accept_word then
    vim.keymap.set("i", config.keymaps.accept_word, function()
      M.accept_partial("word")
    end, { desc = "Pointer: Accept next word" })
  end

  if config.keymaps.accept_line then
    vim.keymap.set("i", config.keymaps.accept_line, function()
      M.accept_partial("line")
    end, { desc = "Pointer: Accept next line" })
  end

  if config.keymaps.dismiss then
    vim.keymap.set({ "i", "n" }, config.keymaps.dismiss, M.dismiss, { desc = "Pointer: Dismiss prediction" })
  end

  if config.keymaps.trigger then
    vim.keymap.set({ "i", "n" }, config.keymaps.trigger, function()
      M.trigger("explicit")
    end, { desc = "Pointer: Trigger prediction" })
  end

  vim.api.nvim_create_user_command("PointerBackend", function(args)
    if args.args ~= "" then return M.switch_backend(args.args) end
    choose_model("Which model should Pointer use?", false, M.switch_backend)
  end, {
    nargs = "?",
    complete = function(lead)
      local matches = {}
      for _, name in ipairs(#offered_backends > 0 and offered_backends or available_backends) do
        if name:find(lead, 1, true) == 1 then
          table.insert(matches, name)
        end
      end
      return matches
    end,
    desc = "Switch active Pointer backend",
  })

  vim.api.nvim_create_user_command("PointerGoal", function(args)
    if args.bang then return M.goal("") end
    M.goal(args.args ~= "" and args.args or nil)
  end, { nargs = "*", bang = true, desc = "Say what you are working on. Alone it shows the goal, and with ! clears it" })
  vim.api.nvim_create_user_command("PointerChat", function(args)
    if args.bang then chat.start_over() end
    M.chat(args.args ~= "" and args.args or nil)
  end, { nargs = "*", bang = true, desc = "Work the goal out with a model. With ! it starts over" })
  vim.api.nvim_create_user_command("PointerChatModel", function(args)
    local use = function(name)
      config.chat_backend = name
      vim.notify(string.format('[pointer.nvim] The chat goes on with %s. To keep it, put chat_backend = "%s" in your setup()', name, name))
    end
    if args.args ~= "" then return use(args.args) end
    choose_model("Which model should you work out the goal with? A bigger one can take its time here.", true, use)
  end, { nargs = "?", complete = function() return offered_backends end, desc = "Pick the model to work out the goal with" })
  vim.api.nvim_create_user_command("PointerToggle", M.toggle, { desc = "Turn Pointer's suggestions on or off" })
  vim.api.nvim_create_user_command("PointerTrust", M.trust_project, { desc = "Use this project's own Pointer settings" })
  vim.api.nvim_create_user_command("PointerStatus", M.status, { desc = "Show Pointer NEP status" })
  vim.api.nvim_create_user_command("PointerStats", function()
    M.stats()
  end, { desc = "Show Pointer latency, cache-hit, and cancellation telemetry" })
  vim.api.nvim_create_user_command("PointerDoctor", function()
    M.doctor()
  end, { desc = "Run Pointer backend health check" })
  vim.api.nvim_create_user_command("PointerExport", function(args)
    M.export_trajectories(args.args)
  end, { nargs = 1, complete = "file", desc = "Export captured trajectories to JSONL" })
  vim.api.nvim_create_user_command("PointerTune", function(args)
    M.configure(parse_tune_arg(args.args))
  end, { nargs = "+", desc = "Tune Pointer hyperparameters live (JSON or key=val)" })
  vim.api.nvim_create_user_command("PointerMissing", function()
    M.trigger("missing")
  end, { desc = "Go and write the next thing that the code uses and that isn't there yet" })
  vim.api.nvim_create_user_command("PointerTrigger", function()
    M.trigger("explicit")
  end, { desc = "Explicitly trigger Pointer prediction" })
end

return M
