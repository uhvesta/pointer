-- Live Headless Neovim E2E UX Test Suite for pointer.nvim + real pointerd!
--
-- Invoked by `tests/e2e/run_all.mjs` via:
--   nvim --headless -u NONE -l tests/e2e/neovim_ux_test.lua
--
-- Exercises:
--   1. Real Neovim buffers, extmarks (`pointer_nep` namespace), and `vim.diagnostic.set`
--   2. Real `pointerd --stdio` spawned via `vim.fn.jobstart`
--   3. Real Copilot SDK simulator (`copilot-sdk`) & Gemini Neon HTTP subagent (`gemini-neon`)
--   4. Full 3-file Cursor-Flow Tab -> Tab -> Tab cross-file refactor (`types.rs` -> `button.rs` -> `form.rs`)
--   5. Real Neovim buffer switching + cursor jump + virtual-line diff preview + buffer mutation
--   6. Zero-latency forward stability when typing ahead in `calc.rs`
--   7. Live `:PointerBackend gemini-neon` hot-swap inside Neovim

local repo_root = vim.env.POINTER_REPO_ROOT
local work_dir = vim.env.POINTER_WORK_DIR
local pointerd_bin = vim.env.POINTER_DAEMON_BIN
local config_path = vim.env.POINTER_CONFIG_PATH

assert(repo_root and work_dir and pointerd_bin and config_path, "missing required POINTER_* env vars")

vim.opt.rtp:prepend(repo_root .. "/editors/nvim")
vim.cmd.cd(work_dir)

local pointer = require("pointer")
local rpc = require("pointer.rpc")

local function wait_for(predicate, timeout_ms, label)
  local ok = vim.wait(timeout_ms or 4000, predicate, 20)
  if not ok then
    error("TIMEOUT waiting for: " .. (label or "condition"))
  end
end

local function ns_extmarks(bufnr)
  local ns = vim.api.nvim_get_namespaces()["pointer_nep"]
  if not ns then return {} end
  return vim.api.nvim_buf_get_extmarks(bufnr, ns, 0, -1, { details = true })
end

-- Press keys as the user does. Calling the function behind a mapping would hide what Neovim forbids
-- while a mapping runs.
local function press(keys)
  vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes(keys, true, false, true), "mx", false)
end

local results = {
  editor = "neovim",
  nvim_version = tostring(vim.version().major) .. "." .. tostring(vim.version().minor) .. "." .. tostring(vim.version().patch),
  scenarios = {},
}

local function record(name, passed, details)
  table.insert(results.scenarios, { name = name, passed = passed, details = details })
  assert(passed, "FAILED scenario [" .. name .. "]: " .. vim.inspect(details))
end

-- Setup pointer.nvim with real pointerd binary and E2E config
pointer.setup({
  cmd = { pointerd_bin, "--stdio", "--config", config_path },
  backend = "copilot-sdk",
  debounce_ms = 25,
  auto_trigger = false, -- driven explicitly & deterministically in UX script
})

wait_for(function() return rpc.is_running() end, 2000, "pointerd running")

-- Open all 3 project files so cross-file context graph knows the workspace
vim.cmd.edit("src/button.rs")
local button_buf = vim.api.nvim_get_current_buf()
vim.cmd.edit("src/form.rs")
local form_buf = vim.api.nvim_get_current_buf()
vim.cmd.edit("src/types.rs")
local types_buf = vim.api.nvim_get_current_buf()

-- Give didOpen notifications a moment to flush
vim.wait(80)

-- === Scenario 1: Cross-File Refactor (Tab -> Tab -> Tab) with Copilot SDK ===
local t0 = (vim.uv or vim.loop).hrtime()

-- User edits src/types.rs to add `pub aria_label: String,`
vim.api.nvim_buf_set_lines(types_buf, 0, -1, false, {
  "pub struct ButtonProps {",
  "    pub label: String,",
  "    pub aria_label: String,",
  "}",
})
vim.api.nvim_win_set_cursor(0, { 3, 26 })
rpc.notify("pointer/didChange", {
  uri = "src/types.rs",
  text = table.concat(vim.api.nvim_buf_get_lines(types_buf, 0, -1, false), "\n"),
  version = 2,
})

-- Compiler/LSP reports missing field `aria_label` in button.rs and form.rs
local diag_ns = vim.api.nvim_create_namespace("rust_analyzer_sim")
vim.diagnostic.set(diag_ns, button_buf, {
  {
    lnum = 3,
    col = 4,
    end_lnum = 3,
    end_col = 15,
    severity = vim.diagnostic.severity.ERROR,
    message = "missing field `aria_label` in initializer of `ButtonProps`",
    code = "E0063",
  },
})
vim.diagnostic.set(diag_ns, form_buf, {
  {
    lnum = 3,
    col = 4,
    end_lnum = 3,
    end_col = 15,
    severity = vim.diagnostic.severity.ERROR,
    message = "missing field `aria_label` in initializer of `ButtonProps`",
    code = "E0063",
  },
})
vim.wait(80)

-- Trigger prediction in src/types.rs -> should render cross-file jump hint extmark to src/button.rs!
pointer.trigger("automatic")
wait_for(function() return pointer.has_prediction() end, 4000, "jump prediction in types.rs")

local marks1 = ns_extmarks(types_buf)
local jump_hint_text = marks1[1] and marks1[1][4] and marks1[1][4].virt_text and marks1[1][4].virt_text[1][1] or ""
record("nvim_cross_file_jump_hint_rendered", jump_hint_text:find("src/button.rs:4", 1, true) ~= nil, {
  virt_text = jump_hint_text,
})

-- User presses <Tab> -> Neovim jumps to src/button.rs line 4!
press("<Tab>")
local cur_file = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(0), ":.")
local cur_pos = vim.api.nvim_win_get_cursor(0)
record("nvim_tab_jumped_across_files", cur_file == "src/button.rs" and cur_pos[1] == 4, {
  file = cur_file,
  line = cur_pos[1],
})

-- Changes within a line read in whole words.
local ui = require("pointer.ui")
local from, to, text = ui.in_whole_words("get(userId, é)", 4, 8, "account")
assert(from == 4 and to == 10 and text == "accountId", vim.inspect({ from, to, text }))
from, to, text = ui.in_whole_words("a + b", 2, 3, "-")
assert(from == 2 and to == 3 and text == "-", vim.inspect({ from, to, text }))

-- After jumping, pointer.nvim automatically triggers prediction at src/button.rs -> renders diff virt_lines!
wait_for(function() return pointer.has_prediction() end, 4000, "edit prediction in button.rs")
local marks2 = ns_extmarks(vim.api.nvim_get_current_buf())
local has_diff_preview = marks2[1] and marks2[1][4] and marks2[1][4].virt_lines and #marks2[1][4].virt_lines > 0
record("nvim_multiline_diff_preview_rendered", has_diff_preview == true, {
  virt_lines_count = has_diff_preview and #marks2[1][4].virt_lines or 0,
})

-- User presses <Tab> -> applies aria_label edit in src/button.rs AND chains next jump to src/form.rs!
vim.diagnostic.reset(diag_ns, vim.api.nvim_get_current_buf())
press("<Tab>")
local button_after = table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), "\n")
record("nvim_tab_applied_edit_in_button_rs", button_after:find('aria_label: "Save Changes".into()', 1, true) ~= nil, {
  content = button_after,
})

-- Chained after_accept jump to src/form.rs! A quick second <Tab> waits for it.
assert(not pointer.has_prediction())
press("<Tab>")
wait_for(function() return vim.api.nvim_buf_get_name(0):find("form.rs", 1, true) end, 4000, "chained jump to form.rs")
local cur_file2 = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(0), ":.")
record("nvim_tab_chain_jumped_to_form_rs", cur_file2 == "src/form.rs", { file = cur_file2 })

-- Wait for edit in form.rs and accept with Tab!
wait_for(function() return pointer.has_prediction() end, 4000, "edit prediction in form.rs")
vim.diagnostic.reset(diag_ns, form_buf)
press("<Tab>")
local form_after = table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), "\n")
local flow_ms = math.floor(((vim.uv or vim.loop).hrtime() - t0) / 1e6)
record("nvim_3file_cursor_flow_complete", form_after:find('aria_label: "Cancel Action".into()', 1, true) ~= nil, {
  total_flow_ms = flow_ms,
})

-- === Scenario 2: Live Backend Hot-Swap to Gemini Neon + Inline Ghost Text + 0ms Forward Stability ===
vim.cmd("PointerBackend gemini-neon")
vim.wait(100)

vim.cmd.edit("src/calc.rs")
local calc_buf = vim.api.nvim_get_current_buf()
vim.api.nvim_win_set_cursor(0, { 2, 20 })
vim.wait(60)

pointer.trigger("explicit")
wait_for(function() return pointer.has_prediction() end, 4000, "inline ghost text from gemini-neon")
local calc_marks = ns_extmarks(calc_buf)
local ghost_text = calc_marks[1] and calc_marks[1][4] and calc_marks[1][4].virt_text and calc_marks[1][4].virt_text[1][1] or ""
record("nvim_gemini_neon_inline_ghost_text", ghost_text == "ute_total(items);", {
  ghost_text = ghost_text,
})

-- User types ahead (`ute_`) -> 0ms speculative prefix hit!
vim.api.nvim_buf_set_lines(calc_buf, 1, 2, false, { "    let total = compute_" })
vim.api.nvim_win_set_cursor(0, { 2, 24 })
rpc.notify("pointer/didChange", {
  uri = "src/calc.rs",
  text = table.concat(vim.api.nvim_buf_get_lines(calc_buf, 0, -1, false), "\n"),
  version = 2,
})
vim.wait(40)

local spec_done = false
local spec_pred = nil
rpc.request("pointer/predict", {
  uri = "src/calc.rs",
  position = { line = 1, column = 24 },
  trigger = "automatic",
}, function(_, res)
  spec_pred = res
  spec_done = true
end)
wait_for(function() return spec_done end, 2000, "speculative hit")
record("nvim_zero_latency_forward_stability", spec_pred and spec_pred.from_cache == true and spec_pred.latency_ms == 0, {
  from_cache = spec_pred and spec_pred.from_cache,
  latency_ms = spec_pred and spec_pred.latency_ms,
  remaining = spec_pred and spec_pred.action.edits[1].new_text,
})

-- Switch back to Copilot SDK for power-user Scenarios 9-12
-- Without a name, it asks which one, with every model that the Copilot plan has.
local function pick_model(command, backend)
  local offered
  vim.ui.select = function(items, options, choose)
    offered = vim.tbl_map(options.format_item, items)
    choose(vim.tbl_filter(function(item) return item.backend == backend end, items)[1])
  end
  vim.cmd(command)
  wait_for(function() return offered end, 15000, "the list of models")
  return table.concat(offered, "\n")
end
local function active_backend()
  local status
  rpc.request("pointer/status", {}, function(_, res) status = res.status end)
  wait_for(function() return status end, 2000, "status")
  return status.active_backend
end
local offered_models = pick_model("PointerBackend", "copilot/mai-code-sim")
local picked_backend = active_backend()
record("nvim_every_copilot_model_can_be_picked", picked_backend == "copilot/mai-code-sim"
  and offered_models:find("MAI Code (stand-in) · GitHub Copilot · costs 0.25x the base rate", 1, true) ~= nil
  and not offered_models:find("Turned off", 1, true), { offered = offered_models, active = picked_backend })
pick_model("PointerChatModel", "copilot-sdk")
pick_model("PointerBackend", "copilot-sdk")
vim.wait(100)

-- === Scenario 9: Multi-hunk surgical rename (line 3 untouched) ===
local user_v1 = {
  "function getUser(userId: string) {",
  "  const cached = cache.get(userId);",
  '  const url = "/users/";',
  "  return cached ?? fetch(userId);",
  "}",
}
vim.fn.writefile(user_v1, work_dir .. "/src/user.ts")
vim.cmd.edit("src/user.ts")
local user_buf = vim.api.nvim_get_current_buf()
vim.wait(60)
local user_v2 = {
  "function getUser(accountId: string) {",
  "  const cached = cache.get(userId);",
  '  const url = "/users/";',
  "  return cached ?? fetch(userId);",
  "}",
}
vim.api.nvim_buf_set_lines(user_buf, 0, -1, false, user_v2)
vim.api.nvim_win_set_cursor(0, { 1, 26 })
vim.bo[user_buf].filetype = "typescript"
vim.api.nvim_exec_autocmds("TextChanged", { buffer = user_buf })
vim.wait(60)
pointer.trigger("automatic")
wait_for(function() return pointer.has_prediction() end, 4000, "multi-hunk rename prediction")
local rename_marks = ns_extmarks(user_buf)
-- The new name stands right behind the old one, or below it where Neovim can't draw within a line.
local drawn = {}
for _, mark in ipairs(rename_marks) do
  for _, chunk in ipairs(mark[4].virt_text or {}) do table.insert(drawn, chunk[1]) end
  for _, line in ipairs(mark[4].virt_lines or {}) do table.insert(drawn, line[1][1]) end
end
local wanted_drawn = vim.fn.has("nvim-0.10") == 1 and { "accountId", "accountId" }
  or { "+   const cached = cache.get(accountId);", "+   return cached ?? fetch(accountId);" }
press("<Tab>")
local user_after = vim.api.nvim_buf_get_lines(user_buf, 0, -1, false)
record(
  "nvim_multi_hunk_surgical_rename",
  vim.deep_equal(drawn, wanted_drawn)
    and user_after[2] == "  const cached = cache.get(accountId);"
    and user_after[3] == '  const url = "/users/";'
    and user_after[4] == "  return cached ?? fetch(accountId);",
  { drawn = drawn, lines = user_after }
)

-- === Scenario 10: UTF-8 multibyte inline completion (emoji prefix) ===
local utf8_lines = {
  "fn demo(items: &[i32]) {",
  "    /* 🚀✨ */ let total = comp",
  "}",
}
vim.fn.writefile(utf8_lines, work_dir .. "/src/utf8.rs")
vim.cmd.edit("src/utf8.rs")
local utf8_buf = vim.api.nvim_get_current_buf()
local utf8_line2 = vim.api.nvim_buf_get_lines(utf8_buf, 1, 2, false)[1]
vim.api.nvim_win_set_cursor(0, { 2, #utf8_line2 })
vim.wait(60)
pointer.trigger("explicit")
wait_for(function() return pointer.has_prediction() end, 4000, "utf8 inline completion")
press("a<Tab>") -- in Insert mode, as when typing
local utf8_after = vim.api.nvim_buf_get_lines(utf8_buf, 1, 2, false)[1]
record(
  "nvim_utf8_multibyte_inline_completion",
  utf8_after == "    /* 🚀✨ */ let total = compute_total(items);",
  { line = utf8_after }
)

-- === Scenario 11: Word-by-word partial acceptance ===
local partial_lines = {
  "fn run(items: &[i32]) {",
  "    let total = comp",
  "}",
}
vim.fn.writefile(partial_lines, work_dir .. "/src/partial.rs")
vim.cmd.edit("src/partial.rs")
local partial_buf = vim.api.nvim_get_current_buf()
vim.api.nvim_win_set_cursor(0, { 2, 20 })
vim.wait(60)
pointer.trigger("explicit")
wait_for(function() return pointer.has_prediction() end, 4000, "partial accept prediction")
assert(pointer.accept_partial("word"), "expected partial word accept")
wait_for(function()
  local cur = vim.api.nvim_buf_get_lines(partial_buf, 1, 2, false)[1]
  return cur == "    let total = compute_total"
end, 2000, "partial word applied to buffer")
vim.wait(40)
local partial_line2 = vim.api.nvim_buf_get_lines(partial_buf, 1, 2, false)[1]
local has_rem = pointer.has_prediction()
local rem_marks = ns_extmarks(partial_buf)
local rem_ghost = rem_marks[1] and rem_marks[1][4] and rem_marks[1][4].virt_text and rem_marks[1][4].virt_text[1][1] or ""
record(
  "nvim_partial_accept_word_by_word",
  partial_line2 == "    let total = compute_total" and has_rem and rem_ghost == "(items);",
  { line = partial_line2, remaining_ghost = rem_ghost }
)

-- === Scenario 12: Yank / clipboard intent + statusline ===
rpc.notify("pointer/didYank", {
  uri = "src/api.rs",
  text = "pub struct ApiUser {\n    pub id: u64,\n    pub email: String,\n}",
})
local dto_lines = {
  "pub fn to_dto(u: ApiUser) -> UserDto {",
  "    UserDto { }",
  "}",
}
vim.fn.writefile(dto_lines, work_dir .. "/src/dto.rs")
vim.cmd.edit("src/dto.rs")
local dto_buf = vim.api.nvim_get_current_buf()
vim.api.nvim_win_set_cursor(0, { 2, 14 })
vim.wait(60)
pointer.trigger("explicit")
wait_for(function() return pointer.has_prediction() end, 4000, "yank intent prediction")
press("<Tab>")
local dto_after = table.concat(vim.api.nvim_buf_get_lines(dto_buf, 0, -1, false), "\n")
local status_str = pointer.statusline()
record(
  "nvim_yank_clipboard_intent_and_statusline",
  dto_after:find("id: u.id, email: u.email", 1, true) ~= nil and status_str:find("copilot-sdk", 1, true) ~= nil,
  { content = dto_after, statusline = status_str }
)

-- === Scenario 13: BufWritePost didSave + telemetry stats ===
vim.cmd("write")
vim.wait(40)
local stats_done = false
local stats_res = nil
pointer.stats(function(_, res)
  stats_res = res
  stats_done = true
end)
wait_for(function() return stats_done end, 2000, "telemetry stats response")
record(
  "nvim_did_save_and_telemetry_stats",
  stats_res ~= nil
    and (stats_res.total_predictions or 0) >= 8
    and (stats_res.speculative_cache_hits or 0) >= 1,
  { stats = stats_res }
)

-- === Scenario 14: Duplicate closing-delimiter dedup & in-flight cancel ===
local view_lines = { "render(title);" }
vim.fn.writefile(view_lines, work_dir .. "/src/view.ts")
vim.cmd.edit("src/view.ts")
local view_buf = vim.api.nvim_get_current_buf()
vim.bo[view_buf].filetype = "typescript"
vim.api.nvim_win_set_cursor(0, { 1, 12 })
vim.wait(60)
-- Rapid double trigger exercises $/cancelRequest on the first in-flight request.
pointer.trigger("explicit")
pointer.trigger("explicit")
wait_for(function() return pointer.has_prediction() end, 4000, "dedup suffix prediction")
press("<Tab>")
local view_after = vim.api.nvim_buf_get_lines(view_buf, 0, 1, false)[1]
record(
  "nvim_inflight_cancel_and_dedup_suffix",
  view_after == "render(title, count);",
  { line = view_after }
)

-- === Undo takes back the suggestion alone, and counts as a no (recorded as scenario 17) ===
local undone = { said = {} }
vim.api.nvim_buf_set_lines(view_buf, 0, -1, false, { "", "render(title);" })
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press("i// note<Esc>")
vim.api.nvim_exec_autocmds("TextChanged", { buffer = view_buf }) -- a script gets none by itself
vim.api.nvim_win_set_cursor(0, { 2, 12 })
pointer.trigger("explicit")
wait_for(function() return pointer.has_prediction() end, 4000, "suggestion to undo")
undone.before = vim.api.nvim_buf_get_lines(view_buf, 0, -1, false)
press("i<Tab><Esc>")
undone.accepted = vim.api.nvim_buf_get_lines(view_buf, 0, -1, false)
vim.wait(400)
press("u")
undone.after = vim.api.nvim_buf_get_lines(view_buf, 0, -1, false)
vim.api.nvim_exec_autocmds("TextChanged", { buffer = view_buf })
pointer.trigger("automatic")
vim.wait(400)
undone.offered_again = pointer.has_prediction()

local notify = vim.notify
vim.notify = function(text) table.insert(undone.said, text) end
vim.cmd("PointerToggle")
pointer.trigger("explicit")
vim.cmd("PointerToggle")
vim.notify = notify

-- === Errors that arrive after the last key show where to go next, without asking the model ===
local late = {}
do
  pointer.setup({ auto_trigger = true, cmd = { pointerd_bin, "--stdio", "--config", config_path }, backend = "copilot-sdk" })
  vim.wait(300)
  vim.fn.writefile({ "fn load() {}" }, work_dir .. "/src/late_a.rs")
  vim.fn.writefile({ "fn main() {", "    open_it(load);", "}" }, work_dir .. "/src/late_b.rs")
  vim.cmd.edit("src/late_b.rs")
  local other = vim.api.nvim_get_current_buf()
  vim.cmd.edit("src/late_a.rs")
  local here = vim.api.nvim_get_current_buf()
  vim.api.nvim_buf_set_lines(here, 0, -1, false, { "fn load() {}", "fn wanted_flag() {}" })
  vim.api.nvim_win_set_cursor(0, { 2, 18 })
  vim.api.nvim_exec_autocmds("TextChanged", { buffer = here })
  vim.wait(500)
  late.before = pointer.has_prediction()
  vim.diagnostic.set(diag_ns, other, {
    { lnum = 1, col = 4, end_lnum = 1, end_col = 8, severity = 1, message = "`load` needs `wanted_flag`" },
  })
  vim.wait(2000, pointer.has_prediction, 20)
  local marks = ns_extmarks(here)
  late.hint = marks[1] and marks[1][4].virt_text and marks[1][4].virt_text[1][1] or ""
  vim.diagnostic.reset(diag_ns, other)
  pointer.dismiss()
end
record("nvim_late_errors_offer_the_jump", not late.before and late.hint:find("src/late_b.rs:2", 1, true) ~= nil, late)

-- === Scenario 15: secrets stay here ===
local sent = {}
for _, name in ipairs({ "notify", "request" }) do
  local original = rpc[name]
  rpc[name] = function(method, params, ...)
    table.insert(sent, vim.json.encode({ method, params }))
    return original(method, params, ...)
  end
end
vim.fn.writefile({ "TOKEN=hunter2" }, work_dir .. "/.env.local")
vim.cmd.edit(".env.local")
press("x")
vim.fn.writefile({ "real text" }, work_dir .. "/notes.txt")
vim.cmd.edit("notes.txt")
vim.wait(60)
local all_sent = table.concat(sent, "\n")
record("nvim_secret_files_are_never_sent", all_sent:find("real text") ~= nil and not all_sent:find("unter2"), {
  sent = #sent,
})

-- === Scenario 16: :checkhealth asks the model, and finds the daemon by itself ===
vim.cmd("checkhealth pointer")
local health = table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), "\n")
pointer.setup({ cmd = false })
record(
  "nvim_checkhealth_and_daemon_lookup",
  health:find("In use: copilot%-sdk") ~= nil
    and health:find("copilot%-sdk answered in %d+ ms") ~= nil
    and pointer.daemon_command()[1]:find(repo_root, 1, true) == 1,
  { health = health, command = pointer.daemon_command() }
)

record(
  "nvim_undo_takes_back_only_the_suggestion_and_means_no",
  vim.deep_equal(undone.before, undone.after)
    and not vim.deep_equal(undone.before, undone.accepted)
    and not undone.offered_again
    and (undone.said[2] or ""):find("Suggestions are off", 1, true) ~= nil,
  undone
)

-- === Scenario 18: what the language server knows about names ===
local asked = {}
vim.fn.writefile({ "export interface User {", "  email: string;", "}" }, work_dir .. "/src/user.ts")
vim.fn.writefile({ "const é = 1; const user = load();" }, work_dir .. "/src/names.ts")
vim.cmd.edit("src/names.ts")
local client_id = vim.lsp.start({
  name = "stand-in",
  cmd = function()
    local closing = false
    return {
      request = function(method, params, reply)
        if method == "initialize" then
          reply(nil, { capabilities = { typeDefinitionProvider = true, definitionProvider = true } })
        elseif method == "textDocument/typeDefinition" then
          table.insert(asked, params.position)
          local start = { line = 0, character = 17 }
          reply(nil, { { uri = vim.uri_from_fname(work_dir .. "/src/user.ts"), range = { start = start, ["end"] = start } } })
        else
          reply(nil, nil)
        end
        return true, 1
      end,
      notify = function() return true end,
      is_closing = function() return closing end,
      terminate = function() closing = true end,
    }
  end,
})
sent = {}
vim.wait(50)
vim.api.nvim_win_set_cursor(0, { 1, 25 })
vim.api.nvim_exec_autocmds("CursorMoved", {})
local told
vim.wait(1500, function()
  for _, message in ipairs(sent) do
    if message:find("didResolve", 1, true) and message:find('"user"', 1, true) then told = vim.json.decode(message)[2] end
  end
  return told ~= nil
end, 20)
record(
  "nvim_asks_the_language_server_what_names_are",
  told ~= nil and told.path == vim.uri_to_fname(vim.uri_from_fname(work_dir .. "/src/user.ts")) and told.line == 0
    and vim.deep_equal(asked[1], { line = 0, character = 19 }),
  { told = told, asked = asked, sent = sent }
)
vim.lsp.stop_client(client_id)

-- === Scenario 19: main.go first, then the files that it needs ===
vim.fn.writefile({ "module todo" }, work_dir .. "/go.mod")
vim.fn.writefile({ "package main" }, work_dir .. "/main.go")
vim.cmd.edit("main.go")
vim.api.nvim_buf_set_lines(0, 1, -1, false, {
  "", 'import "todo/store"', "", "func main() {", '\tstore.Open("todo.db")', "}",
})
vim.cmd("silent write")
vim.api.nvim_win_set_cursor(0, { 7, 1 })
vim.api.nvim_exec_autocmds("TextChanged", {})
local offer
vim.wait(8000, function()
  pointer.trigger("diagnostics")
  vim.wait(150)
  for _, mark in ipairs(ns_extmarks(0)) do
    for _, chunk in ipairs(mark[4].virt_text or {}) do
      if chunk[1]:find("new file", 1, true) then offer = chunk[1] end
    end
  end
  return offer ~= nil
end, 100)
pointer.accept_or_jump()
vim.wait(100)
local created = { name = vim.fn.expand("%:."), on_disk = vim.fn.isdirectory("store") }
vim.api.nvim_buf_set_lines(0, 0, -1, false, { "package store" })
local wrote = pcall(vim.cmd, "silent write")
record(
  "nvim_tab_makes_the_file_that_main_needs",
  offer ~= nil and offer:find("Tab -> new file store/store.go (write `Open` for main.go)", 1, true) ~= nil
    and created.name == "store/store.go" and created.on_disk == 0
    and wrote and vim.fn.filereadable("store/store.go") == 1,
  { offer = offer, created = created, wrote = wrote }
)

-- === Scenario 21: the goal is set in a line or as text, kept outside the project, and cleared ===
local goal = require("pointer.goal")
vim.cmd("PointerGoal a todo server in Go, \"SQLite\" in dev")
wait_for(function() return goal.text() ~= nil end, 2000, "a goal")
local in_a_line = goal.text()
vim.cmd("PointerGoal")
wait_for(function() return vim.bo.buftype == "acwrite" end, 2000, "the goal's window")
local seen_again = vim.api.nvim_get_current_line()
vim.api.nvim_buf_set_lines(0, 0, -1, false, { "A todo server in Go.", "PostgreSQL in prod." })
vim.cmd("wq")
wait_for(function() return goal.text() ~= in_a_line end, 2000, "the longer goal")
local as_text = goal.text()
local kept = table.concat(vim.fn.readfile(vim.env.HOME .. "/.config/pointer/goals.json"), "")
vim.cmd("PointerGoal!")
wait_for(function() return goal.text() == nil end, 2000, "no goal")
record(
  "nvim_goal_is_set_seen_changed_and_cleared",
  in_a_line == 'a todo server in Go, "SQLite" in dev' and seen_again == in_a_line
    and as_text == "A todo server in Go.\nPostgreSQL in prod." and kept:find("PostgreSQL in prod.", 1, true) ~= nil
    and vim.bo.buftype == "",
  { in_a_line = in_a_line, seen_again = seen_again, as_text = as_text, buftype = vim.bo.buftype }
)

-- === Scenario 22: the goal is worked out in a talk, changed by hand, and counts once it is written ===
local chat_done = false
require("pointer.chat").open(nil, function() return "copilot-sdk" end, function() chat_done = true end)
wait_for(function() return vim.fn.bufwinid("pointer://chat") ~= -1 and vim.fn.bufwinid("pointer://goal") ~= -1 end, 2000, "the chat")
local talk = vim.fn.bufnr("pointer://chat")
local chat_starts_here = vim.api.nvim_get_current_buf() == talk
local function lines_of(bufnr) return table.concat(vim.api.nvim_buf_get_lines(bufnr, 0, -1, false), "\n") end
local function say(text)
  vim.api.nvim_set_current_win(vim.fn.bufwinid(talk))
  vim.api.nvim_buf_set_lines(talk, -2, -1, false, { text })
  vim.cmd("write")
end
say("a todo server")
wait_for(function() return goal.draft() == "- a todo server" end, 3000, "the first goal")
say("SQLite in dev")
wait_for(function() return goal.draft() == "- a todo server\n- SQLite in dev" end, 3000, "the goal to grow")
local transcript = lines_of(talk)
local not_in_use_yet = goal.text() == nil
vim.api.nvim_set_current_win(vim.fn.bufwinid("pointer://goal"))
vim.api.nvim_buf_set_lines(0, -1, -1, false, { "- port 8080" })
vim.cmd("write")
wait_for(function() return chat_done end, 2000, "the goal to be used")
record(
  "nvim_goal_is_worked_out_in_a_talk",
  chat_starts_here and not_in_use_yet
    and transcript == "## You\na todo server\n\n## copilot-sdk\nGot it: a todo server\n\n## You\nSQLite in dev\n\n## copilot-sdk\nGot it: SQLite in dev\n\n## You\n"
    and goal.text() == "- a todo server\n- SQLite in dev\n- port 8080",
  { transcript = transcript, goal = goal.text(), chat_starts_here = chat_starts_here, not_in_use_yet = not_in_use_yet }
)
vim.cmd("PointerGoal!")

-- === Scenario 23: files belong to the project around them, wherever Neovim was started ===
local project = require("pointer.project")
local first_root = project.root
local other = vim.fs.normalize(vim.fn.fnamemodify(work_dir, ":p:h")) .. "-other"
vim.fn.mkdir(other .. "/cmd/tool", "p")
vim.fn.mkdir(other .. "/web", "p")
vim.fn.writefile({ "module other" }, other .. "/go.mod")
vim.fn.writefile({ "{}" }, other .. "/web/package.json")
vim.fn.writefile({ "package main", "" }, other .. "/cmd/tool/main.go")
local home = vim.env.HOME
local function root_from(cwd, file)
  vim.cmd.cd(cwd)
  local root = project.root_of(file)
  vim.cmd.cd(work_dir)
  return root
end
local roots = {
  from_elsewhere = root_from("/", other .. "/cmd/tool/main.go") == other,
  from_a_part = root_from(other .. "/cmd", "tool/main.go") == other,
  from_a_part_that_is_one = root_from(other .. "/web", "a.ts") == other .. "/web",
  from_home = root_from(home, home .. "/notes.py") == nil,
}
goal.set("the first project")
wait_for(function() return goal.text() == "the first project" end, 2000, "the first goal")
vim.cmd.edit(other .. "/cmd/tool/main.go")
local after_a_look = project.root
vim.api.nvim_buf_set_lines(0, 1, 2, false, { "func main() {}" })
vim.api.nvim_exec_autocmds("TextChanged", { buffer = 0 })
wait_for(function() return goal.text() == nil end, 2000, "the other project")
local known_as = project.uri(vim.api.nvim_buf_get_name(0))
local jump_goes_to = vim.fn.fnamemodify(project.path("web/new.ts"), ":p")
local indexed = 0
wait_for(function()
  rpc.request("pointer/status", {}, function(_, res) indexed = res.status.indexed_files end)
  return indexed > 0
end, 3000, "its files")
vim.api.nvim_set_current_buf(types_buf)
goal.open()
wait_for(function() return vim.bo.buftype == "acwrite" end, 2000, "the goal's window")
vim.cmd("quit!")
vim.api.nvim_set_current_buf(types_buf)
project.enter_project_of(types_buf)
wait_for(function() return goal.text() == "the first project" end, 2000, "the first project again")
goal.set("")
vim.cmd("bwipeout! " .. vim.fn.fnameescape(other .. "/cmd/tool/main.go"))
vim.fn.delete(other, "rf")
record(
  "nvim_files_belong_to_the_project_around_them",
  roots.from_elsewhere and roots.from_a_part and roots.from_a_part_that_is_one and roots.from_home
    and after_a_look == first_root and known_as == "cmd/tool/main.go" and jump_goes_to == other .. "/web/new.ts",
  { roots = roots, first_root = first_root, after_a_look = after_a_look, known_as = known_as, jump_goes_to = jump_goes_to }
)

rpc.stop()
io.stdout:write("POINTER_NVIM_E2E_JSON:" .. vim.json.encode(results) .. "\n")
vim.cmd("qa!")
