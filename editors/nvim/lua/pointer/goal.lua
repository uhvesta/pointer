-- What the user says they are working on, which every suggestion goes by. The daemon keeps it.
local rpc = require("pointer.rpc")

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

-- The goal in a small window of its own. Writing it sets it.
function M.open(cb)
  M.refresh(function()
    local bufnr = vim.fn.bufnr(NAME)
    if bufnr == -1 then
      bufnr = vim.api.nvim_create_buf(false, true)
      vim.api.nvim_buf_set_name(bufnr, NAME)
      vim.bo[bufnr].buftype = "acwrite"
      vim.bo[bufnr].bufhidden = "wipe"
      vim.api.nvim_create_autocmd("BufWriteCmd", {
        buffer = bufnr,
        callback = function()
          local lines = vim.api.nvim_buf_get_lines(bufnr, 0, -1, false)
          vim.bo[bufnr].modified = false
          M.set(table.concat(lines, "\n"), cb)
        end,
      })
    end
    vim.api.nvim_buf_set_lines(bufnr, 0, -1, false, vim.split(text or "", "\n", { plain = true }))
    vim.bo[bufnr].modified = false
    local window = vim.fn.bufwinid(bufnr)
    if window ~= -1 then return vim.api.nvim_set_current_win(window) end
    vim.cmd("botright 8split")
    vim.api.nvim_win_set_buf(0, bufnr)
    vim.wo.wrap = true
    vim.wo.linebreak = true
    vim.wo.winbar = "What are you building or changing? :wq sets it, and empty means no goal"
  end)
end

return M
