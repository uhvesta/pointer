-- What the user says they are working on, which every suggestion goes by. The daemon keeps it.
local rpc = require("pointer.rpc")
local project = require("pointer.project")

local M = {}

local NAME = "pointer://goal"

local text = nil

local function take(goal)
  text = type(goal) == "table" and goal.text or nil
end
M.take = take

function M.text()
  return text
end

-- It can have changed in another window, or with the branch.
function M.refresh(cb)
  rpc.request("pointer/goal", {}, function(err, goal)
    if not err then take(goal) end
    if cb then cb() end
  end)
end

-- Nothing but space clears it. `cb` is called once it is set.
function M.set(new, cb)
  rpc.request("pointer/setGoal", { text = new }, function(err, goal)
    if err then
      vim.notify("[pointer.nvim] " .. tostring(err.message), vim.log.levels.ERROR)
      return
    end
    take(goal)
    vim.notify("[pointer.nvim] " .. (text and "suggestions go by your goal now" or "no goal set"), vim.log.levels.INFO)
    if cb then cb() end
  end)
end

local function buffer(cb)
  local bufnr, name = project.buffer(NAME)
  if bufnr then return bufnr end
  bufnr = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_name(bufnr, name)
  vim.bo[bufnr].buftype = "acwrite"
  vim.bo[bufnr].bufhidden = "wipe"
  -- They may have gone on in another project by the time that they write it.
  local root = project.root
  vim.api.nvim_create_autocmd("BufWriteCmd", {
    buffer = bufnr,
    callback = function()
      project.enter(root)
      local new = M.draft()
      vim.bo[bufnr].modified = false
      M.set(new, cb)
    end,
  })
  return bufnr
end

-- The goal as it reads in its window, in use or not.
function M.draft()
  local bufnr = project.buffer(NAME)
  if not bufnr then return text or "" end
  return table.concat(vim.api.nvim_buf_get_lines(bufnr, 0, -1, false), "\n")
end

-- Put `new` in the window, where it waits to be written.
function M.show_draft(new)
  local bufnr = project.buffer(NAME)
  if not bufnr then return end
  vim.api.nvim_buf_set_lines(bufnr, 0, -1, false, vim.split(new, "\n", { plain = true }))
  vim.bo[bufnr].modified = new ~= (text or "")
end

local function show(split, cb)
  local bufnr = buffer(cb)
  local window = vim.fn.bufwinid(bufnr)
  if window ~= -1 then return vim.api.nvim_set_current_win(window) end
  vim.cmd(split)
  vim.api.nvim_win_set_buf(0, bufnr)
  vim.wo.wrap = true
  vim.wo.linebreak = true
  vim.wo.winbar = "What are you building or changing? :w uses it, and empty means no goal"
  M.show_draft(text or "")
end

-- The goal in a small window of its own. Writing it sets it.
function M.open(cb)
  M.refresh(function() show("botright 8split", cb) end)
end

function M.open_below(window, cb)
  vim.api.nvim_set_current_win(window)
  show("belowright 10split", cb)
end

return M
