-- Minimal projection trial for P-06 using real Vim edits.
local original = { a = "A", b = "B", c = "C" }
local visible = { "a", "c" }
local ns = vim.api.nvim_create_namespace("phase0-projection")
local buf = vim.api.nvim_get_current_buf()
local undo_levels = vim.bo.undolevels
vim.bo.undolevels = -1
vim.api.nvim_buf_set_lines(buf, 0, -1, false, { original.a, original.c })
vim.bo.undolevels = undo_levels
local marks = {}
for row, id in ipairs(visible) do
  marks[id] = vim.api.nvim_buf_set_extmark(buf, ns, row - 1, 0, { right_gravity = false })
end

-- Derive a plan for this fixture only when all visible rows still have unique identities.
local function plan()
  local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, true)
  assert(#lines == #visible, "ambiguous projection")
  local result, seen = {}, {}
  for _, id in ipairs(visible) do
    local pos = vim.api.nvim_buf_get_extmark_by_id(buf, ns, marks[id], {})
    local row = assert(pos[1], "missing row") + 1
    assert(lines[row] and not seen[row], "ambiguous row identity")
    seen[row] = true
    if original[id] ~= lines[row] then
      result[#result + 1] = { kind = "rename", id = id, from = original[id], to = lines[row] }
    end
  end
  return result
end
assert(#plan() == 0)
vim.cmd.normal({ args = { "gg0ciwA2" .. string.char(27) }, bang = true })
local changed = plan()
assert(vim.deep_equal(changed, {{ kind = "rename", id = "a", from = "A", to = "A2" }}))
assert(original.b == "B")
vim.cmd("let &undolevels = &undolevels")
vim.cmd("silent undo")
assert(vim.deep_equal(vim.api.nvim_buf_get_lines(buf, 0, -1, true), {"A", "C"}), vim.inspect(vim.api.nvim_buf_get_lines(buf, 0, -1, true)))
assert(#plan() == 0)
vim.cmd.normal({ args = {"ggJ"}, bang = true })
assert(not pcall(plan), "a joined row must not become a destructive operation")
io.stdout:write(vim.json.encode({ id = "P-06", hidden_b = original.b, plan = changed,
  filter_only = 0, after_undo = 0, joined_rows_rejected = true }), "\n")
