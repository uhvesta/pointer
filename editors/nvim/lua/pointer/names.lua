-- Ask the language server what the names around the cursor are, and tell the daemon, so that the
-- model knows the fields of a variable whose type nobody wrote down.
local rpc = require("pointer.rpc")
local ui = require("pointer.ui")
local project = require("pointer.project")

local M = {}

local timer = nil

local function client_for(bufnr, method)
  local list = vim.lsp.get_clients or vim.lsp.get_active_clients
  for _, client in ipairs(list({ bufnr = bufnr })) do
    if client.supports_method(method) then return client end
  end
end

-- Call `use` with the first place that the server names, or with nothing.
local function ask(bufnr, method, place, use)
  local client = client_for(bufnr, method)
  if not client then return use(nil) end
  local line = vim.api.nvim_buf_get_lines(bufnr, place.line, place.line + 1, false)[1] or ""
  local column = ui.char_to_byte_col(bufnr, place.line, place.column)
  if client.offset_encoding ~= "utf-8" then
    local utf32, utf16 = vim.str_utfindex(line, column)
    column = client.offset_encoding == "utf-32" and utf32 or utf16
  end
  client.request(method, {
    textDocument = vim.lsp.util.make_text_document_params(bufnr),
    position = { line = place.line, character = column },
  }, function(_, result)
    if type(result) ~= "table" then return use(nil) end
    use(result.uri and result or result[1])
  end, bufnr)
end

local function look_up(bufnr, position)
  -- By the time of an answer, the file can have another name.
  local function uri() return project.uri(vim.api.nvim_buf_get_name(bufnr)) end
  rpc.request("pointer/unresolved", { uri = uri(), position = position }, function(_, names)
    if type(names) ~= "table" or not vim.api.nvim_buf_is_valid(bufnr) then return end
    for _, item in ipairs(names) do
      local function tell(found)
        local target = found and (found.targetUri or found.uri)
        if not vim.api.nvim_buf_is_valid(bufnr) or not target or target:sub(1, 7) ~= "file://" then return false end
        local range = found.targetSelectionRange or found.targetRange or found.range
        rpc.notify("pointer/didResolve", {
          uri = uri(),
          name = item.name,
          path = vim.uri_to_fname(target),
          line = range.start.line,
        })
        return true
      end
      local function definition() ask(bufnr, "textDocument/definition", item.position, tell) end
      -- The type of a variable, but the function itself when it is called.
      if item.is_call then
        definition()
      else
        ask(bufnr, "textDocument/typeDefinition", item.position, function(found)
          if not tell(found) then definition() end
        end)
      end
    end
  end)
end

function M.look_up_soon(bufnr, position)
  if not client_for(bufnr, "textDocument/definition") then return end
  timer = timer or (vim.uv or vim.loop).new_timer()
  timer:stop()
  timer:start(150, 0, vim.schedule_wrap(function()
    if vim.api.nvim_buf_is_valid(bufnr) and rpc.is_running() then look_up(bufnr, position) end
  end))
end

return M
