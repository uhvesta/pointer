-- Work out in a conversation what to build. The talk is a buffer: what stands below the last line
-- that says "You" is the next message, and writing the buffer sends it. The goal so far is in the
-- window below, where it can be changed. It is in use once that one is written too.
local rpc = require("pointer.rpc")
local goal = require("pointer.goal")
local project = require("pointer.project")

local M = {}

local NAME = "pointer://chat"
local YOU = "## You"
local HINT = "Talk the goal through: :w sends what is under the last \"## You\". The goal is below, and :w there uses it"

local waiting = false
-- The goal as it read when the last message was sent.
local sent_with = nil

local function append(bufnr, lines)
  vim.api.nvim_buf_set_lines(bufnr, -1, -1, false, lines)
  local window = vim.fn.bufwinid(bufnr)
  if window ~= -1 then vim.api.nvim_win_set_cursor(window, { vim.api.nvim_buf_line_count(bufnr), 0 }) end
end

local function message(bufnr)
  local lines = vim.api.nvim_buf_get_lines(bufnr, 0, -1, false)
  for i = #lines, 1, -1 do
    if lines[i] == YOU then return vim.trim(table.concat(vim.list_slice(lines, i + 1), "\n")) end
  end
  return vim.trim(table.concat(lines, "\n"))
end

local function send(bufnr, backend)
  vim.bo[bufnr].modified = false
  local said = message(bufnr)
  if said == "" or waiting then return end
  waiting = true
  sent_with = goal.draft()
  local root = project.root
  append(bufnr, { "", "_Thinking…_" })
  local at = vim.api.nvim_buf_line_count(bufnr) - 1
  rpc.request("pointer/chat", { text = said, goal = sent_with, backend = backend() }, function(err, answer)
    waiting = false
    if not vim.api.nvim_buf_is_valid(bufnr) then return end
    vim.api.nvim_buf_set_lines(bufnr, at - 1, at + 1, false, {})
    if err then
      vim.bo[bufnr].modified = false
      vim.notify("[pointer.nvim] " .. tostring(type(err.data) == "table" and err.data.problem or err.message), vim.log.levels.ERROR)
      return
    end
    local lines = vim.split(answer.text, "\n", { plain = true })
    table.insert(lines, 1, "")
    table.insert(lines, 2, "## " .. answer.backend)
    vim.list_extend(lines, { "", YOU, "" })
    append(bufnr, lines)
    vim.bo[bufnr].modified = false
    -- What they have changed meanwhile counts.
    if type(answer.goal) == "string" and project.root == root and goal.draft() == sent_with then goal.show_draft(answer.goal) end
  end)
end

-- `said` is the first message, for someone who knows it already. `backend` tells which model to talk
-- with. `done` is called when the goal is set.
function M.open(said, backend, done)
  goal.refresh(function()
    local bufnr, name = project.buffer(NAME)
    if not bufnr then
      bufnr = vim.api.nvim_create_buf(false, true)
      vim.api.nvim_buf_set_name(bufnr, name)
      local root = project.root
      vim.bo[bufnr].buftype = "acwrite"
      vim.bo[bufnr].bufhidden = "hide"
      vim.bo[bufnr].filetype = "markdown"
      vim.api.nvim_create_autocmd("BufWriteCmd", {
        buffer = bufnr,
        callback = function()
          project.enter(root)
          send(bufnr, backend)
        end,
      })
      vim.api.nvim_buf_set_lines(bufnr, 0, -1, false, { YOU, "" })
      vim.bo[bufnr].modified = false
    end
    local window = vim.fn.bufwinid(bufnr)
    if window == -1 then
      vim.cmd("botright vsplit")
      window = vim.api.nvim_get_current_win()
      vim.api.nvim_win_set_buf(window, bufnr)
      vim.wo.wrap = true
      vim.wo.linebreak = true
      vim.wo.winbar = HINT
    end
    vim.api.nvim_set_current_win(window)
    goal.open_below(window, done)
    vim.api.nvim_set_current_win(window)
    vim.api.nvim_win_set_cursor(window, { vim.api.nvim_buf_line_count(bufnr), 0 })
    if said then
      append(bufnr, vim.split(said, "\n", { plain = true }))
      send(bufnr, backend)
    end
  end)
end

function M.start_over()
  local bufnr = project.buffer(NAME)
  if bufnr then vim.api.nvim_buf_delete(bufnr, { force = true }) end
  waiting = false
  rpc.request("pointer/resetChat", {})
end

return M
