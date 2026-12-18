local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

type Call = { path: string, value: string }

local discoverDelay = 0
local discoverScripts: { any } = {}
local existingSource: { [string]: string } = {}
local materialized: { [string]: string } = {}

local function fakeScript(path: string)
	return {
		Name = path,
		Parent = true,
		Source = existingSource[path] or "",
		ClassName = "ModuleScript",
		IsA = function(_, class: string)
			return class == "LuaSourceContainer" or class == "Instance"
		end,
		Destroy = function() end,
	}
end

local fakeTreeBuilder = {
	discover = function()
		if discoverDelay > 0 then
			task.wait(discoverDelay)
		end
		return { mappings = {}, fixedClass = {}, deferred = {}, scripts = discoverScripts }
	end,
	materializeFile = function(snap: any)
		local prior = existingSource[snap.path]
		materialized[snap.path] = snap.kind
		local inst = fakeScript(snap.path)
		if prior ~= nil and prior ~= snap.content then
			return inst, prior
		end
		inst.Source = snap.content
		return inst, nil
	end,
}

local modules = {
	TreeBuilder = fakeTreeBuilder,
	Sha256 = { hex = function(s: string)
		return "sha:" .. s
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

local changeHistory = {
	TryBeginRecording = function()
		return "rec"
	end,
	FinishRecording = function() end,
}

local function newApplier()
	local env = setmetatable({
		task = task,
		Enum = { FinishRecordingOperation = { Commit = 1, Cancel = 2 } },
		game = { GetService = function()
			return changeHistory
		end },
		script = node("Applier"),
		require = function(target)
			return modules[target.name]
		end,
	}, { __index = getfenv() })
	local Applier = luau.load(fs.readFile("src/sync/Applier.luau"), { debugName = "Applier", environment = env })()
	local applier = Applier.new(function() end)
	applier:setBootstrapPreviewMode(true)
	local acks: { Call } = {}
	local naks: { Call } = {}
	local diverged: { Call } = {}
	applier:setBootstrapSnapshotHook(function() end)
	applier:setApplyHooks(function(path: string, sha: string)
		table.insert(acks, { path = path, value = sha })
	end, function(path: string, reason: string)
		table.insert(naks, { path = path, value = reason })
	end)
	applier:setBootstrapDivergeHook(function(path: string, _kind: string, content: string)
		table.insert(diverged, { path = path, value = content })
	end)
	return applier, acks, naks, diverged
end

local opened = { type = "project_opened", daemon_version = "0.6.2", project = { name = "P", tree = {} }, initial_files = {} }

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

do
	local applier, acks, naks = newApplier()
	applier:dispatch({ type = "file_created", path = "src/A.luau", kind = "module_script", content = "a", sha256 = "sha:a" })
	applier:dispatch({ type = "file_changed", path = "src/A.luau", content = "a", sha256 = "sha:a" })
	applier:dispatch({ type = "file_deleted", path = "src/A.luau" })
	applier:dispatch({ type = "file_renamed", old_path = "src/A.luau", new_path = "src/B.luau", kind = "module_script", content = "a", sha256 = "sha:a" })
	check("pushes before bootstrap are refused, not dropped", #naks == 4 and #acks == 0)
	check("refused rename names the new path", naks[4] ~= nil and naks[4].path == "src/B.luau")
end

do
	discoverDelay = 0.2
	local applier, acks, naks = newApplier()
	task.spawn(applier.dispatch, applier, opened)
	task.wait(0.05)
	applier:dispatch({ type = "file_changed", path = "src/A.luau", content = "a", sha256 = "sha:a" })
	check("push during discovery is refused", #naks == 1 and #acks == 0)
	task.wait(0.3)
	discoverDelay = 0
end

do
	local applier, acks, naks, diverged = newApplier()
	applier:dispatch(opened)
	existingSource["src/Taken.luau"] = "studio version"
	applier:dispatch({ type = "file_created", path = "src/Taken.luau", kind = "module_script", content = "disk version", sha256 = "sha:disk version" })
	check("create over a different Studio script is refused", #naks == 1 and #acks == 0)
	check("the Studio script is reported back as a divergence", diverged[1] ~= nil and diverged[1].value == "studio version")
	existingSource["src/Taken.luau"] = nil
end

do
	local applier, acks, naks = newApplier()
	applier:dispatch(opened)
	applier:dispatch({ type = "file_created", path = "src/New.luau", kind = "module_script", content = "x", sha256 = "sha:x" })
	check("plain create is acknowledged", #acks == 1 and acks[1].value == "sha:x" and #naks == 0)
end

do
	local applier, acks, naks = newApplier()
	applier:dispatch(opened)
	applier:dispatch({ type = "file_changed", path = "src/Main.server.luau", content = "s", sha256 = "sha:s" })
	applier:dispatch({ type = "file_changed", path = "src/Ui.client.lua", content = "c", sha256 = "sha:c" })
	applier:dispatch({ type = "file_changed", path = "src/Pkg/init.luau", content = "m", sha256 = "sha:m" })
	check("untracked change to a server script is materialized", materialized["src/Main.server.luau"] == "script")
	check("untracked change to a client script is materialized", materialized["src/Ui.client.lua"] == "local_script")
	check("untracked change to an init module is materialized", materialized["src/Pkg/init.luau"] == "module_script")
	check("materialized changes are acknowledged", #acks == 3 and #naks == 0)
	applier:dispatch({ type = "file_changed", path = "src/data.json", content = "{}", sha256 = "sha:{}" })
	check("untracked non-script change is still refused", #naks == 1 and materialized["src/data.json"] == nil)
end

do
	local scripts = {}
	for i = 1, 3000 do
		local path = `src/M{i}.luau`
		table.insert(scripts, { path = path, kind = "module_script", studio_content = string.rep("x", 200), instance = fakeScript(path) })
	end
	discoverScripts = scripts
	local applier = newApplier()
	local done = false
	local yields = 0
	task.spawn(function()
		applier:dispatch(opened)
		done = true
	end)
	while not done and yields < 1000 do
		yields += 1
		task.wait()
	end
	check("bootstrap snapshot loop finishes", done)
	discoverScripts = {}
end

do
	local applier = newApplier()
	local mismatches = 0
	local accepted: { string } = {}
	applier:setProjectRootMismatchHook(function()
		mismatches += 1
	end)
	applier:setProjectRootAcceptedHook(function(root: string)
		table.insert(accepted, root)
	end)
	applier:setExpectedProjectRoot("D:\\Games\\Alpha")
	applier:dispatch({ type = "project_opened", daemon_version = "0.6.2", project_root = "d:/games/alpha/", project = { name = "P", tree = {} }, initial_files = {} })
	check("same project root in another spelling is accepted", mismatches == 0 and accepted[1] == "d:/games/alpha/")
	applier:dispatch({ type = "file_created", path = "src/Ok.luau", kind = "module_script", content = "o", sha256 = "sha:o" })

	local other = newApplier()
	local otherMismatch = 0
	local otherBootstrapped = true
	other:setProjectRootMismatchHook(function()
		otherMismatch += 1
	end)
	other:setApplyHooks(function()
		otherBootstrapped = true
	end, function()
		otherBootstrapped = false
	end)
	other:setExpectedProjectRoot("D:/Games/Alpha")
	other:dispatch({ type = "project_opened", daemon_version = "0.6.2", project_root = "D:/Games/Beta", project = { name = "P", tree = {} }, initial_files = {} })
	other:dispatch({ type = "file_created", path = "src/X.luau", kind = "module_script", content = "x", sha256 = "sha:x" })
	check("a different project root is refused before any change", otherMismatch == 1 and otherBootstrapped == false)

	local fresh = newApplier()
	local freshMismatch = 0
	fresh:setProjectRootMismatchHook(function()
		freshMismatch += 1
	end)
	fresh:setExpectedProjectRoot(nil)
	fresh:dispatch({ type = "project_opened", daemon_version = "0.6.2", project_root = "D:/Games/Beta", project = { name = "P", tree = {} }, initial_files = {} })
	check("no bound root accepts the first project", freshMismatch == 0)
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
print("all applier apply checks passed")
