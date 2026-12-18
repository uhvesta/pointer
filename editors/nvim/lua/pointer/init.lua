-- pointer.nvim: Cursor-Tab-style Next Edit Prediction & Cross-File Intent Inference for Neovim.
local rpc = require("pointer.rpc")
local ui = require("pointer.ui")

local M = {}

local config = {
  cmd = { "pointerd", "--stdio" },
  backend = nil,
  config_path = nil,
  debounce_ms = 90,
  auto_trigger = true,
  keymaps = {
    accept_or_jump = "<Tab>",
    dismiss = "<C-]>",
    trigger = "<M-\\>",
  },
}

local enabled = true
local active_prediction = nil
local active_bufnr = nil
local debounce_timer = nil
local buf_versions = {}

local function buf_uri(bufnr)
  local name = vim.api.nvim_buf_get_name(bufnr)
  if name == "" then
    return "untitled://" .. tostring(bufnr)
  end
  return vim.fn.fnamemodify(name, ":.")
end

local function buf_text(bufnr)
  return table.concat(vim.api.nvim_buf_get_lines(bufnr, 0, -1, false), "\n")
end

local function cursor_pos()
  local pos = vim.api.nvim_win_get_cursor(0)
  return { line = pos[1] - 1, column = pos[2] }
end

local function sync_diagnostics(bufnr)
  local raw = vim.diagnostic.get(bufnr)
  local severity_map = {
    [vim.diagnostic.severity.ERROR] = "error",
    [vim.diagnostic.severity.WARN] = "warning",
    [vim.diagnostic.severity.INFO] = "information",
    [vim.diagnostic.severity.HINT] = "hint",
  }
  local out = {}
  for _, d in ipairs(raw) do
    table.insert(out, {
      range = {
        start = { line = d.lnum, column = d.col },
        ["end"] = { line = d.end_lnum or d.lnum, column = d.end_col or d.col },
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

function M.dismiss()
  if active_prediction and active_prediction.id then
    rpc.notify("pointer/feedback", { id = active_prediction.id, outcome = "rejected" })
  end
  active_prediction = nil
  if active_bufnr then
    ui.clear(active_bufnr)
    active_bufnr = nil
  end
end

function M.trigger(kind)
  if not enabled or not rpc.is_running() then return end
  local bufnr = vim.api.nvim_get_current_buf()
  if vim.bo[bufnr].buftype ~= "" then return end

  local uri = buf_uri(bufnr)
  local pos = cursor_pos()
  rpc.request("pointer/predict", {
    uri = uri,
    position = pos,
    trigger = kind or "automatic",
  }, function(err, pred)
    if err or not pred or not pred.action then return end
    if pred.action.kind == "keep" then
      active_prediction = nil
      ui.clear(bufnr)
      return
    end
    active_prediction = pred
    active_bufnr = bufnr
    ui.render_prediction(bufnr, pred)
  end)
end

local function schedule_trigger()
  if not enabled or not config.auto_trigger then return end
  if debounce_timer then
    debounce_timer:stop()
  else
    debounce_timer = (vim.uv or vim.loop).new_timer()
  end
  debounce_timer:start(config.debounce_ms, 0, vim.schedule_wrap(function()
    M.trigger("automatic")
  end))
end

function M.has_prediction()
  return active_prediction ~= nil and active_prediction.action ~= nil and active_prediction.action.kind ~= "keep"
end

function M.accept_or_jump()
  if not M.has_prediction() then
    return false
  end
  local pred = active_prediction
  local bufnr = active_bufnr or vim.api.nvim_get_current_buf()
  active_prediction = nil
  ui.clear(bufnr)

  local action = pred.action
  if action.kind == "edit" and action.edits then
    -- Apply edits in reverse order so earlier offsets stay valid.
    local edits = vim.deepcopy(action.edits)
    table.sort(edits, function(a, b)
      if a.range.start.line ~= b.range.start.line then
        return a.range.start.line > b.range.start.line
      end
      return a.range.start.column > b.range.start.column
    end)
    for _, edit in ipairs(edits) do
      local lines = vim.split(edit.new_text or "", "\n", { plain = true })
      vim.api.nvim_buf_set_text(
        bufnr,
        edit.range.start.line,
        edit.range.start.column,
        edit.range["end"].line,
        edit.range["end"].column,
        lines
      )
    end
    rpc.notify("pointer/feedback", { id = pred.id, outcome = "accepted" })
    -- Immediately check for Tab-Tab-Tab follow-up jump!
    vim.schedule(function()
      M.trigger("after_accept")
    end)
    return true
  elseif action.kind == "jump" and action.target then
    local target = action.target
    local current_uri = buf_uri(bufnr)
    if target.uri ~= current_uri then
      vim.cmd.edit(vim.fn.fnameescape(target.uri))
    end
    local target_line = math.max(1, (target.position.line or 0) + 1)
    local target_col = math.max(0, target.position.column or 0)
    pcall(vim.api.nvim_win_set_cursor, 0, { target_line, target_col })
    rpc.notify("pointer/feedback", { id = pred.id, outcome = "accepted" })
    -- After jumping, automatically predict the edit at the new location!
    vim.schedule(function()
      M.trigger("automatic")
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
  rpc.request("pointer/partialAccept", {
    id = pred.id,
    granularity = granularity or "word",
  }, function(err, res)
    if err or not res or not res.accepted_edit then return end
    local edit = res.accepted_edit
    local lines = vim.split(edit.new_text or "", "\n", { plain = true })
    vim.api.nvim_buf_set_text(
      bufnr,
      edit.range.start.line,
      edit.range.start.column,
      edit.range["end"].line,
      edit.range["end"].column,
      lines
    )
    if res.remaining_prediction then
      active_prediction = res.remaining_prediction
      ui.render_prediction(bufnr, active_prediction)
    else
      active_prediction = nil
      ui.clear(bufnr)
    end
  end)
  return true
end

function M.configure(patch, cb)
  rpc.request("pointer/configure", patch, function(err, res)
    if cb then cb(err, res) end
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

function M.switch_backend(name)
  rpc.request("pointer/switchBackend", { name = name }, function(err, res)
    if err then
      vim.notify("[pointer.nvim] " .. tostring(err.message), vim.log.levels.ERROR)
    else
      vim.notify("[pointer.nvim] active backend: " .. res.active_backend, vim.log.levels.INFO)
    end
  end)
end

function M.status()
  rpc.request("pointer/status", {}, function(err, res)
    if err then
      vim.notify("[pointer.nvim] " .. tostring(err.message), vim.log.levels.ERROR)
      return
    end
    local s = res.status
    vim.notify(
      string.format(
        "[pointer.nvim] backend=%s docs=%d history=%d accept=%.0f%% (%d/%d) available=[%s]",
        s.active_backend,
        s.open_documents,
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

function M.setup(opts)
  config = vim.tbl_deep_extend("force", config, opts or {})

  rpc.start(config.cmd, function()
    rpc.request("pointer/initialize", {
      workspace_root = vim.fn.getcwd(),
      config_path = config.config_path,
      backend = config.backend,
    }, function() end)
  end)

  local group = vim.api.nvim_create_augroup("PointerNEP", { clear = true })

  vim.api.nvim_create_autocmd({ "BufReadPost", "BufEnter" }, {
    group = group,
    callback = function(ev)
      if vim.bo[ev.buf].buftype ~= "" then return end
      buf_versions[ev.buf] = buf_versions[ev.buf] or 1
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
      if vim.bo[ev.buf].buftype ~= "" then return end
      buf_versions[ev.buf] = (buf_versions[ev.buf] or 1) + 1
      rpc.notify("pointer/didChange", {
        uri = buf_uri(ev.buf),
        text = buf_text(ev.buf),
        version = buf_versions[ev.buf],
      })
      schedule_trigger()
    end,
  })

  vim.api.nvim_create_autocmd("CursorMoved", {
    group = group,
    callback = function(ev)
      if vim.bo[ev.buf].buftype ~= "" then return end
      rpc.notify("pointer/didMoveCursor", {
        uri = buf_uri(ev.buf),
        position = cursor_pos(),
      })
    end,
  })

  vim.api.nvim_create_autocmd("DiagnosticChanged", {
    group = group,
    callback = function(ev)
      sync_diagnostics(ev.buf)
    end,
  })

  vim.api.nvim_create_autocmd("BufDelete", {
    group = group,
    callback = function(ev)
      rpc.notify("pointer/didClose", { uri = buf_uri(ev.buf) })
      buf_versions[ev.buf] = nil
    end,
  })

  if config.keymaps.accept_or_jump then
    vim.keymap.set({ "i", "n" }, config.keymaps.accept_or_jump, function()
      if M.accept_or_jump() then
        return ""
      end
      return vim.api.nvim_replace_termcodes(config.keymaps.accept_or_jump, true, false, true)
    end, { expr = true, silent = true, desc = "Pointer: Accept edit or jump" })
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
    M.switch_backend(args.args)
  end, { nargs = 1, desc = "Switch active Pointer backend" })

  vim.api.nvim_create_user_command("PointerStatus", M.status, { desc = "Show Pointer NEP status" })
  vim.api.nvim_create_user_command("PointerTrigger", function()
    M.trigger("explicit")
  end, { desc = "Explicitly trigger Pointer prediction" })
  vim.api.nvim_create_user_command("PointerToggle", function()
    enabled = not enabled
    if not enabled then M.dismiss() end
    vim.notify("[pointer.nvim] " .. (enabled and "enabled" or "disabled"), vim.log.levels.INFO)
  end, { desc = "Toggle Pointer NEP" })
end

return M
