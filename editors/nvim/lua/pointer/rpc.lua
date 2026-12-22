-- JSON-RPC 2.0 client over stdio to `pointerd` (newline-delimited JSON).
local M = {}

local job_id = nil
local next_id = 1
local pending = {}
local stdout_buf = ""

function M.is_running()
  return job_id ~= nil and job_id > 0
end

function M.start(cmd, on_ready)
  if M.is_running() then
    if on_ready then on_ready() end
    return true
  end

  if vim.fn.executable(cmd[1]) ~= 1 then
    vim.notify("[pointer.nvim] " .. cmd[1] .. " was not found. See :checkhealth pointer", vim.log.levels.ERROR)
    return false
  end

  stdout_buf = ""
  job_id = vim.fn.jobstart(cmd, {
    rpc = false,
    on_stdout = function(_, data)
      if not data then return end
      for i, chunk in ipairs(data) do
        if i == 1 then
          stdout_buf = stdout_buf .. chunk
        else
          local line = stdout_buf
          stdout_buf = chunk
          if line ~= "" then
            local ok, msg = pcall(vim.json.decode, line)
            if ok and msg and msg.id and pending[msg.id] then
              local cb = pending[msg.id]
              pending[msg.id] = nil
              vim.schedule(function()
                cb(msg.error, msg.result)
              end)
            end
          end
        end
      end
    end,
    on_exit = function()
      job_id = nil
      pending = {}
    end,
  })

  if job_id <= 0 then
    job_id = nil
    vim.notify("[pointer.nvim] failed to start pointerd: " .. table.concat(cmd, " "), vim.log.levels.ERROR)
    return false
  end

  if on_ready then on_ready() end
  return true
end

function M.notify(method, params)
  if not M.is_running() then return end
  local payload = vim.json.encode({
    jsonrpc = "2.0",
    method = method,
    params = params or vim.empty_dict(),
  })
  vim.fn.chansend(job_id, payload .. "\n")
end

function M.request(method, params, cb)
  if not M.is_running() then
    if cb then cb({ message = "pointerd not running" }, nil) end
    return nil
  end
  local id = next_id
  next_id = next_id + 1
  if cb then
    pending[id] = cb
  end
  local payload = vim.json.encode({
    jsonrpc = "2.0",
    id = id,
    method = method,
    params = params or vim.empty_dict(),
  })
  vim.fn.chansend(job_id, payload .. "\n")
  return id
end

function M.stop()
  if M.is_running() then
    M.notify("pointer/shutdown", {})
    vim.fn.jobstop(job_id)
    job_id = nil
  end
end

return M
