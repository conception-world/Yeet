local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

local fakeTreeBuilder = {
	discover = function()
		task.wait(0.2)
		return { mappings = {}, fixedClass = {}, deferred = {}, scripts = {} }
	end,
}
local modules = {
	TreeBuilder = fakeTreeBuilder,
	Sha256 = { hex = function(s: string)
		return tostring(#s)
	end },
	PropertyTable = {},
}
local function node(name: string)
	return setmetatable({ name = name }, {
		__index = function(_, key)
			return node(key)
		end,
	})
end

local function newApplier()
	local env = setmetatable({
		task = task,
		game = { GetService = function()
			return {}
		end },
		script = node("Applier"),
		require = function(target)
			return modules[target.name]
		end,
	}, { __index = getfenv() })
	local Applier = luau.load(fs.readFile("src/sync/Applier.luau"), { debugName = "Applier", environment = env })()
	local applier = Applier.new(function() end)
	applier:setBootstrapPreviewMode(true)
	local snapshots = 0
	applier:setBootstrapSnapshotHook(function()
		snapshots += 1
	end)
	return applier, function()
		return snapshots
	end
end

local opened = { type = "project_opened", daemon_version = "0.7.0", project = { name = "P", tree = {} }, initial_files = {} }

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

do
	local applier, snapshots = newApplier()
	task.spawn(applier.dispatch, applier, opened)
	applier:reset()
	task.wait(0.4)
	check("reset during discover drops the snapshot", snapshots() == 0)
end

do
	local applier, snapshots = newApplier()
	task.spawn(applier.dispatch, applier, opened)
	task.wait(0.05)
	task.spawn(applier.dispatch, applier, opened)
	task.wait(0.5)
	check("second project_opened supersedes the first", snapshots() == 1)
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
