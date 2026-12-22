-- `:checkhealth pointer`
local M = {}

local health = vim.health
local start = health.start or health.report_start
local ok = health.ok or health.report_ok
local warn = health.warn or health.report_warn
local fail = health.error or health.report_error

local function ask(method)
  local answer, problem
  require("pointer.rpc").request(method, {}, function(err, res)
    answer, problem = res, err
  end)
  vim.wait(15000, function() return answer ~= nil or problem ~= nil end, 20)
  return answer, problem
end

function M.check()
  start("pointer")
  if not require("pointer.rpc").is_running() then
    local cmd = require("pointer").daemon_command()[1]
    if vim.fn.executable(cmd) == 1 then
      fail("pointerd is not running", { 'Call require("pointer").setup() in your config' })
    else
      fail(cmd .. " was not found", {
        "Run `cargo build --release` in the pointer checkout",
        'Or name the program: require("pointer").setup({ cmd = { "/path/to/pointerd", "--stdio" } })',
      })
    end
    return
  end
  ok("pointerd is running")

  local report = ask("pointer/doctor")
  for _, backend in ipairs(report and report.backends or {}) do
    if backend.active then
      (backend.ready and ok or warn)("In use: " .. backend.name .. ", " .. backend.detail)
    elseif backend.ready and backend.kind ~= "mock" then
      ok("Also ready: " .. backend.name .. " (:PointerBackend " .. backend.name .. ")")
    end
  end

  local result = ask("pointer/test")
  if result and result.ok then
    ok(string.format("%s answered in %d ms", result.backend, result.latency_ms))
  elseif result then
    fail(result.problem, { result.detail ~= vim.NIL and result.detail or nil })
  else
    fail("The model did not answer within 15 seconds")
  end
end

return M
