-- Extmark-based ghost text, multi-line inline diff, and jump hint renderer for Neovim.
local M = {}

local ns = vim.api.nvim_create_namespace("pointer_nep")

function M.clear(bufnr)
  bufnr = bufnr or 0
  if vim.api.nvim_buf_is_valid(bufnr) then
    vim.api.nvim_buf_clear_namespace(bufnr, ns, 0, -1)
  end
end

function M.render_prediction(bufnr, pred)
  M.clear(bufnr)
  if not pred or not pred.action then return end
  local action = pred.action

  if action.kind == "edit" and action.edits and #action.edits > 0 then
    local edit = action.edits[1]
    local start_line = edit.range.start.line
    local start_col = edit.range.start.column
    local new_lines = vim.split(edit.new_text or "", "\n", { plain = true })

    local line_count = vim.api.nvim_buf_line_count(bufnr)
    if start_line >= line_count then return end

    local is_insertion = edit.range.start.line == edit.range["end"].line
      and edit.range.start.column == edit.range["end"].column

    if is_insertion and #new_lines == 1 then
      -- Classic inline ghost text (`inline` on Neovim 0.10+, `overlay` fallback on 0.9).
      local virt_pos = vim.fn.has("nvim-0.10") == 1 and "inline" or "overlay"
      vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, start_col, {
        virt_text = { { new_lines[1], "Comment" } },
        virt_text_pos = virt_pos,
        hl_mode = "combine",
      })
    else
      -- Multi-line insertion or replacement diff preview.
      local virt_lines = {}
      for _, l in ipairs(new_lines) do
        table.insert(virt_lines, { { "+ " .. l, "DiffAdd" } })
      end
      if action.next_jump then
        local j = action.next_jump
        table.insert(virt_lines, {
          { string.format("  ⇥ next: %s:%d", j.uri, j.position.line + 1), "DiagnosticHint" },
        })
      end
      vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, 0, {
        virt_lines = virt_lines,
        virt_lines_above = false,
      })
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
      virt_text = { { label, "DiagnosticInfo" } },
      virt_text_pos = "eol",
    })
  end
end

return M
