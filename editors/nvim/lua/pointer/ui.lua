-- Extmark-based ghost text, multi-hunk inline diff, and jump hint renderer for Neovim.
-- Supports both Neovim 0.9 (`overlay` fallback) and 0.10+ (`inline`), with full UTF-8 safety.
local M = {}

local ns = vim.api.nvim_create_namespace("pointer_nep")

local function setup_highlights()
  vim.api.nvim_set_hl(0, "PointerGhostText", { link = "Comment", default = true })
  vim.api.nvim_set_hl(0, "PointerDiffAdd", { link = "DiffAdd", default = true })
  vim.api.nvim_set_hl(0, "PointerDiffDelete", { link = "DiffDelete", default = true })
  vim.api.nvim_set_hl(0, "PointerJumpHint", { link = "DiagnosticInfo", default = true })
end

setup_highlights()

-- Convert 0-indexed Unicode char column to 0-indexed byte offset safely (works on Neovim 0.9+).
function M.char_to_byte_col(bufnr, line0, char_col)
  local line = vim.api.nvim_buf_get_lines(bufnr, line0, line0 + 1, false)[1] or ""
  if char_col <= 0 then return 0 end
  local char_len = vim.fn.strchars(line)
  if char_col >= char_len then return #line end
  local b = vim.fn.byteidx(line, char_col)
  if b < 0 then return #line end
  return b
end

-- Convert 0-indexed byte offset to 0-indexed Unicode char column safely (works on Neovim 0.9+).
function M.byte_to_char_col(bufnr, line0, byte_col)
  local line = vim.api.nvim_buf_get_lines(bufnr, line0, line0 + 1, false)[1] or ""
  if byte_col <= 0 then return 0 end
  if byte_col >= #line then return vim.fn.strchars(line) end
  local c = vim.fn.charidx(line, byte_col)
  if c < 0 then return vim.fn.strchars(line) end
  return c
end

function M.clear(bufnr)
  bufnr = bufnr or 0
  if vim.api.nvim_buf_is_valid(bufnr) then
    vim.api.nvim_buf_clear_namespace(bufnr, ns, 0, -1)
  end
end

function M.render_prediction(bufnr, pred)
  M.clear(bufnr)
  if type(pred) ~= "table" or type(pred.action) ~= "table" then return end
  if not vim.api.nvim_buf_is_valid(bufnr) then return end
  local action = pred.action

  if action.kind == "edit" and action.edits and #action.edits > 0 then
    local line_count = vim.api.nvim_buf_line_count(bufnr)
    local virt_pos = vim.fn.has("nvim-0.10") == 1 and "inline" or "overlay"

    for idx, edit in ipairs(action.edits) do
      local is_last = (idx == #action.edits)
      local start_line = edit.range.start.line
      local end_line = edit.range["end"].line
      if start_line < line_count then
        local start_byte = M.char_to_byte_col(bufnr, start_line, edit.range.start.column or 0)
        local new_lines = vim.split(edit.new_text or "", "\n", { plain = true })
        local is_insertion = (start_line == end_line)
          and (edit.range.start.column == edit.range["end"].column)

        if is_insertion then
          local opts = {
            virt_text = { { new_lines[1], "PointerGhostText" } },
            virt_text_pos = virt_pos,
            hl_mode = "combine",
          }
          local virt_lines = {}
          for i = 2, #new_lines do
            table.insert(virt_lines, { { new_lines[i], "PointerGhostText" } })
          end
          if is_last and action.next_jump then
            local j = action.next_jump
            local hint = string.format("  ⇥ next: %s:%d", j.uri, j.position.line + 1)
            if #virt_lines > 0 then
              table.insert(virt_lines, { { hint, "PointerJumpHint" } })
            else
              table.insert(opts.virt_text, { hint, "PointerJumpHint" })
            end
          end
          if #virt_lines > 0 then
            opts.virt_lines = virt_lines
            opts.virt_lines_above = false
          end
          vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, start_byte, opts)
        else
          -- Replacement / deletion hunk: highlight replaced span and preview added lines below.
          local clamped_end_line = math.min(end_line, line_count - 1)
          local end_byte = M.char_to_byte_col(bufnr, clamped_end_line, edit.range["end"].column or 0)
          local virt_lines = {}
          if edit.new_text ~= "" then
            for _, l in ipairs(new_lines) do
              table.insert(virt_lines, { { "+ " .. l, "PointerDiffAdd" } })
            end
          end
          if is_last and action.next_jump then
            local j = action.next_jump
            table.insert(virt_lines, {
              { string.format("  ⇥ next: %s:%d", j.uri, j.position.line + 1), "PointerJumpHint" },
            })
          end
          local opts = {
            end_row = clamped_end_line,
            end_col = end_byte,
            hl_group = "PointerDiffDelete",
          }
          if #virt_lines > 0 then
            opts.virt_lines = virt_lines
            opts.virt_lines_above = false
          end
          vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, start_byte, opts)
        end
      end
    end
  elseif action.kind == "jump" and action.target then
    local target = action.target
    local cursor = vim.api.nvim_win_get_cursor(0)
    local cur_line = math.max(0, cursor[1] - 1)
    local label = string.format(
      "  ⇥ Tab -> %s:%d%s",
      target.uri,
      target.position.line + 1,
      target.reason and (" (" .. target.reason .. ")") or ""
    )
    vim.api.nvim_buf_set_extmark(bufnr, ns, cur_line, 0, {
      virt_text = { { label, "PointerJumpHint" } },
      virt_text_pos = "eol",
    })
  end
end

return M
