local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

local SCRIPT_CLASSES = { Script = true, LocalScript = true, ModuleScript = true }

local childrenOf: { [any]: { any } } = {}
local stateOf: { [any]: { [string]: any } } = {}

local function newInstance(className: string, name: string?): any
	local state: { [string]: any } = { ClassName = className, Name = name or className, Source = "" }
	local inst = {}
	local methods = {
		IsA = function(_, class: string): boolean
			if class == className or class == "Instance" then
				return true
			end
			return class == "LuaSourceContainer" and SCRIPT_CLASSES[className] == true
		end,
		GetChildren = function()
			return table.clone(childrenOf[inst])
		end,
		FindFirstChild = function(_, childName: string)
			for _, child in childrenOf[inst] do
				if child.Name == childName then
					return child
				end
			end
			return nil
		end,
		IsDescendantOf = function(_, ancestor: any): boolean
			local cursor = stateOf[inst].Parent
			while cursor ~= nil do
				if cursor == ancestor then
					return true
				end
				cursor = stateOf[cursor].Parent
			end
			return false
		end,
		Destroy = function()
			for _, child in table.clone(childrenOf[inst]) do
				child:Destroy()
			end
			(inst :: any).Parent = nil
		end,
	}
	childrenOf[inst] = {}
	stateOf[inst] = state
	return setmetatable(inst, {
		__index = function(_, key)
			if methods[key] ~= nil then
				return methods[key]
			end
			return state[key]
		end,
		__newindex = function(_, key, value)
			if key == "Parent" then
				local old = state.Parent
				if old ~= nil then
					local list = childrenOf[old]
					local at = table.find(list, inst)
					if at ~= nil then
						table.remove(list, at)
					end
				end
				state.Parent = value
				if value ~= nil then
					table.insert(childrenOf[value], inst)
				end
			else
				state[key] = value
			end
		end,
	})
end

local changeHistory = {
	TryBeginRecording = function()
		return "rec"
	end,
	FinishRecording = function() end,
}


local function node(name: string): any
	return setmetatable({ name = name }, {
		__index = function(_, key)
			return node(key)
		end,
	})
end

local function load(path: string, modules: { [string]: any }): any
	local moduleEnv = setmetatable({
		task = task,
		Enum = { FinishRecordingOperation = { Commit = 1, Cancel = 2 } },
		Instance = { new = newInstance },
		game = { GetService = function()
			return changeHistory
		end },
		script = node("script"),
		require = function(target)
			return modules[target.name]
		end,
	}, { __index = getfenv() })
	return luau.load(fs.readFile(path), { debugName = path, environment = moduleEnv })()
end

local TreeBuilder = load("src/sync/TreeBuilder.luau", {})
local Sha256 = load("src/sync/Sha256.luau", {})
local Applier = load("src/sync/Applier.luau", { TreeBuilder = TreeBuilder, Sha256 = Sha256, PropertyTable = {} })

type Call = { path: string, value: string }

local function newApplier()
	local service = newInstance("ReplicatedStorage")
	local root = newInstance("Folder", "src")
	root.Parent = service
	local applier = Applier.new(function() end)
	applier.mappings = { src = root }
	applier.bootstrapped = true
	local acks: { Call } = {}
	local naks: { Call } = {}
	local diverged: { Call } = {}
	applier:setApplyHooks(function(path: string, sha: string)
		table.insert(acks, { path = path, value = sha })
	end, function(path: string, reason: string)
		table.insert(naks, { path = path, value = reason })
	end)
	applier:setBootstrapDivergeHook(function(path: string, _kind: string, content: string)
		table.insert(diverged, { path = path, value = content })
	end)
	return applier, root, acks, naks, diverged
end

local function create(applier: any, path: string, content: string)
	applier:dispatch({ type = "file_created", path = path, kind = "module_script", content = content, sha256 = Sha256.hex(content) })
	return applier.fileToInstance[path]
end

local function change(applier: any, path: string, content: string)
	applier:dispatch({ type = "file_changed", path = path, content = content, sha256 = Sha256.hex(content) })
end

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

do
	local applier, _, acks, naks, diverged = newApplier()
	local shop = create(applier, "src/Shop.luau", "v0")
	shop.Source = "collaborator edit"
	change(applier, "src/Shop.luau", "disk version")
	check("a disk change over a Studio edit the daemon never saw is refused", shop.Source == "collaborator edit")
	check("the refused push is reported as not applied", #naks == 1 and naks[1].path == "src/Shop.luau" and #acks == 1)
	check("Studio's version is sent so the daemon raises a conflict", diverged[1] ~= nil and diverged[1].value == "collaborator edit")
	change(applier, "src/Shop.luau", "resolved")
	check("once reported, the next push applies", shop.Source == "resolved" and #acks == 2)
end

do
	local applier, _, acks, naks, diverged = newApplier()
	local inSync = create(applier, "src/A.luau", "a0")
	change(applier, "src/A.luau", "a1")
	check("a disk change over an in-sync script applies", inSync.Source == "a1" and #acks == 2 and #naks == 0)
	local same = create(applier, "src/B.luau", "b0")
	same.Source = "b1"
	change(applier, "src/B.luau", "b1")
	check("Studio already holding the pushed content is acknowledged", #acks == 4 and #naks == 0 and #diverged == 0)
end

do
	local applier, _, acks, naks, diverged = newApplier()
	local edited = create(applier, "src/C.luau", "c0")
	edited.Source = "c edit"
	applier:dispatch({ type = "file_deleted", path = "src/C.luau" })
	check("a disk delete over an unsent Studio edit is refused", edited.Parent ~= nil and #naks == 1)
	check("the kept script is sent so the daemon raises a conflict", diverged[1] ~= nil and diverged[1].value == "c edit")
	local clean = create(applier, "src/D.luau", "d0")
	applier:dispatch({ type = "file_deleted", path = "src/D.luau" })
	check("a delete of an in-sync script applies", clean.Parent == nil and acks[#acks].value == "")
end

do
	local applier, _, _, naks, diverged = newApplier()
	local f = create(applier, "src/F.luau", "v1")
	f.Source = "v2 offline"
	applier:recordSelfEdit("src/F.luau", Sha256.hex("v2 offline"), false)
	change(applier, "src/F.luau", "v1")
	check("a replayed push does not overwrite an edit queued while offline", f.Source == "v2 offline" and #naks == 1)
	check("the offline edit is reported as a divergence", diverged[1] ~= nil and diverged[1].value == "v2 offline")
	local g = create(applier, "src/G.luau", "g0")
	g.Source = "g1"
	applier:recordSelfEdit("src/G.luau", Sha256.hex("g1"), true)
	change(applier, "src/G.luau", "g2")
	check("an edit sent while connected counts as synced", g.Source == "g2" and #naks == 1)
end

do
	local applier, _, _, naks = newApplier()
	local k = create(applier, "src/K.luau", "k0")
	create(applier, "src/L.luau", "l0")
	k.Source = "k offline"
	applier:recordSelfEdit("src/K.luau", Sha256.hex("k offline"), false)
	applier:dispatch({ type = "resumed", session_id = "s", replayed = 1 })
	change(applier, "src/L.luau", "l1")
	change(applier, "src/K.luau", "k from disk")
	check("an offline edit counts as synced once the resume replay is done", k.Source == "k from disk" and #naks == 0)
end

do
	local applier, _, _, naks = newApplier()
	local m = create(applier, "src/M.luau", "m0")
	m.Source = "m offline"
	applier:recordSelfEdit("src/M.luau", Sha256.hex("m offline"), false)
	applier:dispatch({ type = "resumed", session_id = "s", replayed = 1 })
	change(applier, "src/M.luau", "m0")
	check("a push replayed on resume does not overwrite an offline edit", m.Source == "m offline" and #naks == 1)
end

do
	local applier, _, _, _, diverged = newApplier()
	local h = create(applier, "src/H.luau", "h0")
	h.Source = "h collaborator"
	applier:dispatch({
		type = "file_renamed",
		old_path = "src/H.luau",
		new_path = "src/H2.luau",
		kind = "module_script",
		content = "h0",
		sha256 = Sha256.hex("h0"),
	})
	check("a rename over an unsent Studio edit still renames", h.Name == "H2")
	check("a rename does not overwrite an unsent Studio edit", h.Source == "h collaborator")
	check("the kept content is reported at the new path", diverged[1] ~= nil and diverged[1].path == "src/H2.luau")
end

do
	local applier, root = newApplier()
	create(applier, "src/Feature/Deep/A.luau", "a")
	local feature = root:FindFirstChild("Feature")
	applier:dispatch({ type = "file_deleted", path = "src/Feature/Deep/A.luau" })
	check("a daemon delete removes the empty folders the plugin made", feature ~= nil and feature.Parent == nil)
	check("the mount root stays", root.Parent ~= nil)

	create(applier, "src/Keep/A.luau", "a")
	create(applier, "src/Keep/B.luau", "b")
	applier:dispatch({ type = "file_deleted", path = "src/Keep/A.luau" })
	check("a folder that still has a child stays", root:FindFirstChild("Keep") ~= nil)

	local mine = newInstance("Folder", "Mine")
	mine.Parent = root
	create(applier, "src/Mine/X.luau", "x")
	applier:dispatch({ type = "file_deleted", path = "src/Mine/X.luau" })
	check("a folder the plugin did not make stays", mine.Parent == root)

	create(applier, "src/Lib/X.luau", "x")
	local lib = root:FindFirstChild("Lib")
	applier.mappings["src/Lib"] = lib
	applier:dispatch({ type = "file_deleted", path = "src/Lib/X.luau" })
	check("a folder that is a project mount stays", lib ~= nil and lib.Parent == root)

	create(applier, "src/Old/R.luau", "r")
	local old = root:FindFirstChild("Old")
	applier:dispatch({
		type = "file_renamed",
		old_path = "src/Old/R.luau",
		new_path = "src/New/R.luau",
		kind = "module_script",
		content = "r",
		sha256 = Sha256.hex("r"),
	})
	check("a daemon rename removes the folder it emptied", old ~= nil and old.Parent == nil and root:FindFirstChild("New") ~= nil)
end

do
	check("a current daemon needs no update", Applier.updateNote("0.7.0", "0.7.0", "0.7.0") == nil)
	check("an old daemon asks for a newer extension", (Applier.updateNote("0.6.2", nil, "0.7.0") or ""):find("update the Yeet extension", 1, true) ~= nil)
	check("a daemon with no version asks for an update", Applier.updateNote(nil, nil, "0.7.0") ~= nil)
	check("a daemon that needs a newer plugin says so", (Applier.updateNote("0.8.0", "0.8.0", "0.7.0") or ""):find("update this plugin", 1, true) ~= nil)

	local applier = Applier.new(function() end)
	local told: string? = nil
	applier:setDaemonOutdatedHook(function(note: string)
		told = note
	end)
	applier:dispatch({ type = "project_opened", daemon_version = "0.6.2", project_root = "D:/Games/Old", project = { name = "P", tree = {} }, initial_files = {} })
	check("an old daemon is refused before anything syncs", told ~= nil and applier.projectRoot == nil and not applier.bootstrapped)
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
print("all applier guard checks passed")
