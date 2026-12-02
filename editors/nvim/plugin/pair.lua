if vim.g.loaded_pair then
  return
end
vim.g.loaded_pair = true

local function hl(name, link)
  vim.api.nvim_set_hl(0, name, { link = link, default = true })
end
hl("PairCursor", "DiagnosticWarn")
hl("PairCursorLabel", "Comment")
hl("PairSelect", "Visual")
hl("PairPoint", "Search")
hl("PairExternal", "DiffChange")
hl("PairLabel", "DiagnosticVirtualTextInfo")

local cmd = vim.api.nvim_create_user_command
local pair = function()
  return require("pair")
end

cmd("PairStart", function()
  pair().start()
end, { desc = "Start pair in this project" })
cmd("PairStop", function()
  pair().stop()
end, { desc = "Stop pair" })
cmd("PairSay", function(o)
  pair().message(o.args)
end, { nargs = "+", desc = "Tell the agent something" })
cmd("PairInterrupt", function()
  pair().interrupt()
end, { desc = "Stop the agent now" })
cmd("PairPause", function()
  pair().pause()
end, {})
cmd("PairResume", function()
  pair().resume()
end, {})
cmd("PairTurn", function(o)
  pair().turn(o.args ~= "" and o.args or "user")
end, { nargs = "?", complete = function()
  return { "user", "agent" }
end, desc = "Take the turn (user) or hand it back (agent)" })
cmd("PairSpeed", function(o)
  pair().speed(o.args)
end, { nargs = "?", complete = function()
  return { "50", "100", "150", "200", "300", "default" }
end, desc = "Typing speed in words a minute (no argument: pick from a menu)" })
cmd("PairLog", function()
  pair().show_narration()
end, { desc = "Show the narration log" })
