local fs = require("@lune/fs")
local luau = require("@lune/luau")

local function stub(): any
	return setmetatable({}, {
		__index = function()
			return stub()
		end,
		__call = function()
			return stub()
		end,
	})
end

local env = setmetatable({
	game = {
		GetService = function()
			return setmetatable({
				GenerateGUID = function()
					return "guid"
				end,
			}, {
				__index = function()
					return stub()
				end,
			})
		end,
	},
	Enum = stub(),
	DockWidgetPluginGuiInfo = stub(),
	UDim = stub(),
	UDim2 = stub(),
	script = stub(),
	require = function()
		return stub()
	end,
	task = {
		delay = function() end,
		defer = function() end,
		spawn = function() end,
		wait = function() end,
	},
	warn = function() end,
	print = function() end,
}, { __index = getfenv() })

local ConflictResolver =
	luau.load(fs.readFile("src/ui/ConflictResolver.luau"), { debugName = "ConflictResolver", environment = env })()

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

local function hunk(id: string, studio: string, disk: string)
	return {
		id = id,
		base_range = { 0, 1 },
		studio_range = { 0, 1 },
		fs_range = { 0, 1 },
		studio_text = studio,
		fs_text = disk,
		context_before = "",
		context_after = "",
	}
end

local function editConflict(path: string)
	return {
		path = path,
		script_kind = "module_script",
		conflict_kind = { kind = "edit" },
		base_content = "base\n",
		studio_content = "studio\n",
		fs_content = "disk\n",
		hunks = { hunk("hunk_0", "studio a\n", "disk a\n"), hunk("hunk_1", "studio b\n", "disk b\n") },
	}
end

local function deletedInStudio(path: string)
	return {
		path = path,
		script_kind = "module_script",
		conflict_kind = { kind = "delete_vs_edit", deleted = "studio" },
		base_content = "base\n",
		studio_content = nil,
		fs_content = "disk\n",
		hunks = { hunk("hunk_0", "", "disk\n") },
	}
end

local function newResolver()
	local resolved: { any } = {}
	local resolver = ConflictResolver.new(stub())
	resolver:setHandlers({
		onResolve = function(resolution)
			table.insert(resolved, resolution)
		end,
		onCancel = function() end,
		onAbandon = function() end,
		onLineByLine = function() end,
	})
	return resolver, resolved
end

do
	local resolver, resolved = newResolver()
	resolver:enqueue({ editConflict("src/Math.luau") })
	resolver:_onApply()
	check("apply with no side chosen sends nothing", #resolved == 0 and #resolver.queue == 1)
	check("no hunk starts with a side chosen", resolver.queue[1].choices.hunk_0.choice == nil and resolver.queue[1].choices.hunk_1.choice == nil)
	resolver:_onChoose("hunk_0", "keep_fs")
	resolver:_onApply()
	check("apply with one hunk still open sends nothing", #resolved == 0)
	resolver:_onChoose("hunk_1", "keep_studio")
	resolver:_onApply()
	local sent = resolved[1]
	check(
		"apply sends exactly the chosen sides",
		sent ~= nil and sent.hunks.hunk_0.choice == "keep_fs" and sent.hunks.hunk_1.choice == "keep_studio"
	)
end

do
	local resolver, resolved = newResolver()
	resolver:enqueue({ deletedInStudio("src/Gone.luau"), editConflict("src/Kept.luau") })
	resolver:_onResolveAll("keep_studio")
	check("resolve all as Studio resolves the edit conflict", #resolved == 1 and resolved[1].path == "src/Kept.luau")
	check(
		"resolve all as Studio leaves a deletion for the user to pick",
		#resolver.queue == 1 and resolver.queue[1].conflict.path == "src/Gone.luau" and resolver.current == 1
	)
	resolver:_onResolveAll("keep_fs")
	check("resolve all as IDE keeps the disk edit of the same file", #resolved == 2 and #resolver.queue == 0)
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
print("all conflict resolver checks passed")
