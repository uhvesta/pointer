-- Which project a file belongs to. The daemon knows one project at a time and reads its files, so it
-- should be neither a part of the project nor everything in the home folder.
local rpc = require("pointer.rpc")

local M = {}

local MANIFESTS = {
  "go.mod", "Cargo.toml", "package.json", "deno.json", "pyproject.toml", "setup.py", "Gemfile", "pom.xml",
  "build.gradle", "build.gradle.kts", "composer.json", "mix.exs", "CMakeLists.txt",
}

-- The folder of the project that is in use, or nil for none.
M.root = nil
-- Set by `init`: the daemon's settings to go on with, and what to do with its answer.
M.backend = nil
M.entered = function() end

local function holds(folder, names)
  for _, name in ipairs(names) do
    if (vim.uv or vim.loop).fs_stat(folder .. "/" .. name) then return true end
  end
  return false
end

local function within(path, folder)
  return folder ~= nil and (path == folder or path:sub(1, #folder + 1) == folder .. "/")
end

-- A folder that holds everything is no project, even with a `.git` for someone's settings in it.
local function is_too_wide(folder)
  return folder == vim.fs.normalize("~") or folder == vim.fs.dirname(folder)
end

local function nearest(from, names)
  local folder = from
  while not is_too_wide(folder) do
    if holds(folder, names) then return folder end
    folder = vim.fs.dirname(folder)
  end
end

local function absolute(name)
  return vim.fs.normalize(vim.fn.fnamemodify(name, ":p"), { expand_env = false })
end

function M.root_of(name)
  local path = absolute(name)
  local cwd = vim.fs.normalize(vim.fn.getcwd())
  local is_in_cwd = within(path, cwd) and not is_too_wide(cwd)
  -- Someone who starts in one part of a large repository means that part.
  if is_in_cwd and (holds(cwd, { ".git" }) or holds(cwd, MANIFESTS)) then return cwd end
  local folder = vim.fs.dirname(path)
  local found = nearest(folder, { ".git" }) or nearest(folder, MANIFESTS)
  if found or is_in_cwd then return found or cwd end
  return not is_too_wide(folder) and folder or nil
end

-- What the daemon calls the file.
function M.uri(name)
  local path = absolute(name)
  if M.root and within(path, M.root) then return path:sub(#M.root + 2) end
  return path
end

-- The file that the daemon calls `uri`, as short as it can be from here.
function M.path(uri)
  local is_absolute = uri:sub(1, 1) == "/" or uri:match("^%a:[/\\]")
  return vim.fn.fnamemodify((is_absolute or not M.root) and uri or (M.root .. "/" .. uri), ":.")
end

-- Turn to another project. From here on, files go by the names that they have there.
function M.enter(root)
  if not root or root == M.root or not rpc.is_running() then return end
  M.root = root
  rpc.request("pointer/changeProject", { workspace_root = root, backend = M.backend }, function(err, res)
    if M.root == root then M.entered(err, res) end
  end)
end

-- The buffer called `name` that belongs to this project, and what to call it if there is none yet.
function M.buffer(name)
  local own = name .. "/" .. (M.root or "")
  for _, bufnr in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_get_name(bufnr) == own then return bufnr, own end
  end
  return nil, own
end

-- Someone works on this buffer, which is more than having a look at it.
function M.enter_project_of(bufnr)
  local name = vim.api.nvim_buf_get_name(bufnr)
  if name == "" or vim.bo[bufnr].buftype ~= "" or (M.root and within(absolute(name), M.root)) then return end
  -- `:cd` makes no difference to a file that is open already.
  local root = vim.b[bufnr].pointer_root or M.root_of(name)
  vim.b[bufnr].pointer_root = root
  M.enter(root)
end

return M
