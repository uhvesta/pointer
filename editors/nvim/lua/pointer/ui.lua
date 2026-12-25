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
-- Where <Tab> leads: `src/a.ts:12`, or `new file src/b.ts` for one that is not there yet.
function M.place_of(target)
  if target.is_new then return "new file " .. target.uri end
  return string.format("%s:%d", target.uri, target.position.line + 1)
end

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

local function is_word(char) return char ~= "" and vim.fn.match(char, "\\k") == 0 end

-- Restate a change within one line in whole words: `userId` becoming `accountId` reads better than
-- `user` becoming `account`. Columns count characters.
function M.in_whole_words(line, from, to, text)
  local function at(col) return col >= 0 and vim.fn.strcharpart(line, col, 1) or "" end
  local first, last = vim.fn.strcharpart(text, 0, 1), vim.fn.strcharpart(text, vim.fn.strchars(text) - 1, 1)
  local start, stop = from, to
  if is_word(first) or is_word(at(from)) then
    while is_word(at(start - 1)) do start = start - 1 end
  end
  if is_word(last) or is_word(at(to - 1)) then
    while is_word(at(stop)) do stop = stop + 1 end
  end
  return start, stop, vim.fn.strcharpart(line, start, from - start) .. text .. vim.fn.strcharpart(line, to, stop - to)
end

-- A note at the end of a line that isn't about pressing anything.
function M.say(bufnr, line, text)
  M.clear(bufnr)
  vim.api.nvim_buf_set_extmark(bufnr, ns, line, 0, {
    virt_text = { { "  " .. text, "PointerJumpHint" } },
    virt_text_pos = "eol",
  })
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
            local hint = "  ⇥ next: " .. M.place_of(j)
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
        elseif start_line == end_line and #new_lines == 1 and virt_pos == "inline" then
          -- A change within a line is drawn where it happens, right after what it replaces.
          local line = vim.api.nvim_buf_get_lines(bufnr, start_line, start_line + 1, false)[1] or ""
          local from, to, text =
            M.in_whole_words(line, edit.range.start.column or 0, edit.range["end"].column or 0, edit.new_text)
          local from_byte, to_byte = vim.fn.byteidx(line, from), vim.fn.byteidx(line, to)
          vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, from_byte, {
            end_row = start_line,
            end_col = to_byte,
            hl_group = "PointerDiffDelete",
          })
          if text ~= "" then
            vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, to_byte, {
              virt_text = { { text, "PointerDiffAdd" } },
              virt_text_pos = "inline",
            })
          end
          if is_last and action.next_jump then
            local j = action.next_jump
            vim.api.nvim_buf_set_extmark(bufnr, ns, start_line, 0, {
              virt_text = { { "  ⇥ next: " .. M.place_of(j), "PointerJumpHint" } },
              virt_text_pos = "eol",
            })
          end
        else
          -- Replacement / deletion hunk: highlight replaced span and preview added lines below.
          local clamped_end_line = math.min(end_line, line_count - 1)
          local end_byte = M.char_to_byte_col(bufnr, clamped_end_line, edit.range["end"].column or 0)
          local virt_lines = {}
          if edit.new_text ~= "" then
            if start_line == end_line and #new_lines == 1 then
              -- Without inline text, show the line as it will be.
              local line = vim.api.nvim_buf_get_lines(bufnr, start_line, start_line + 1, false)[1] or ""
              new_lines = { line:sub(1, start_byte) .. edit.new_text .. line:sub(end_byte + 1) }
            end
            for _, l in ipairs(new_lines) do
              table.insert(virt_lines, { { "+ " .. l, "PointerDiffAdd" } })
            end
          end
          if is_last and action.next_jump then
            local j = action.next_jump
            table.insert(virt_lines, {
              { "  ⇥ next: " .. M.place_of(j), "PointerJumpHint" },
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
      "  ⇥ Tab -> %s%s",
      M.place_of(target),
      target.reason and (" (" .. target.reason .. ")") or ""
    )
    vim.api.nvim_buf_set_extmark(bufnr, ns, cur_line, 0, {
      virt_text = { { label, "PointerJumpHint" } },
      virt_text_pos = "eol",
    })
  end
end

return M
