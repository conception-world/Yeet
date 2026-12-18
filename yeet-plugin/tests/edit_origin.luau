local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

local function newSignal()
	local handlers: { [number]: (...any) -> () } = {}
	local nextId = 0
	local signal = {}
	function signal.Connect(_, handler: (...any) -> ())
		nextId += 1
		local id = nextId
		handlers[id] = handler
		return {
			Disconnect = function()
				handlers[id] = nil
			end,
		}
	end
	function signal.Fire(...)
		for _, handler in table.clone(handlers) do
			handler(...)
		end
	end
	return signal
end

local function load(path: string, modules: { [string]: any }?)
	local env = setmetatable({
		task = task,
		game = { JobId = "" },
		script = { Parent = {} },
		require = function(target)
			return (modules or {})[target.name]
		end,
	}, { __index = getfenv() })
	return luau.load(fs.readFile(path), { debugName = path, environment = env })()
end

local EditOrigin = load("src/sync/EditOrigin.luau")
local SourceWatcher = load("src/sync/SourceWatcher.luau")

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

local clock = 100
local function now()
	return clock
end

local function fakeInstance(name: string, parent: any?)
	local inst = {
		Name = name,
		Parent = parent,
		Source = "",
		Destroying = newSignal(),
		AncestryChanged = newSignal(),
		signals = { Source = newSignal(), Name = newSignal() },
	}
	function inst.GetPropertyChangedSignal(self, prop: string)
		return self.signals[prop]
	end
	function inst.IsA(_, class: string)
		return class == "LuaSourceContainer"
	end
	return inst
end

local selected: { any } = {}
local selection = { SelectionChanged = newSignal() }
function selection.Get()
	return selected
end
local scriptEditor = { TextDocumentDidChange = newSignal() }
local changeHistory = {
	OnUndo = newSignal(),
	OnRedo = newSignal(),
	OnRecordingStarted = newSignal(),
	OnRecordingFinished = newSignal(),
}

local othersHere = true
local function newOrigin()
	return EditOrigin.new({
		scriptEditor = scriptEditor,
		selection = selection,
		changeHistory = changeHistory,
		now = now,
		othersPresent = function()
			return othersHere
		end,
	})
end

do
	local theirs = fakeInstance("Theirs", fakeInstance("Folder"))
	local origin = newOrigin()
	othersHere = false
	check("alone in the place, every edit is mine", origin:isLocal(theirs))
	othersHere = true
	check("with a collaborator present, an untouched script is theirs", not origin:isLocal(theirs))
	origin:destroy()
end

do
	local folder = fakeInstance("Folder")
	local mine = fakeInstance("Mine", folder)
	local theirs = fakeInstance("Theirs", folder)
	local origin = newOrigin()
	check("an untouched script counts as a collaborator edit", not origin:isLocal(theirs))

	scriptEditor.TextDocumentDidChange.Fire({ GetScript = function()
		return mine
	end })
	check("typing in my editor marks the script local", origin:isLocal(mine))
	check("typing in my editor does not mark other scripts", not origin:isLocal(theirs))
	clock += 6
	check("the typing mark expires", not origin:isLocal(mine))

	selected = { folder }
	check("a script under my current selection is local", origin:isLocal(theirs))
	selection.SelectionChanged.Fire()
	selected = {}
	clock += 30
	check("a recent selection still counts", origin:isLocal(theirs))
	clock += 31
	check("an old selection no longer counts", not origin:isLocal(theirs))

	changeHistory.OnUndo.Fire()
	check("undo marks every change local for a moment", origin:isLocal(theirs))
	clock += 6
	changeHistory.OnRecordingFinished.Fire()
	check("a plugin recording marks changes local", origin:isLocal(theirs))
	clock += 6
	origin:destroy()
	changeHistory.OnRedo.Fire()
	check("a destroyed tracker stops listening", not origin:isLocal(theirs))
end

do
	local local_ = false
	local sent: { string } = {}
	local deleted: { string } = {}
	local logs: { string } = {}
	local watcher = SourceWatcher.new({
		log = function(line: string)
			table.insert(logs, line)
		end,
		onEdit = function(path: string)
			table.insert(sent, path)
			return true
		end,
		onDelete = function(path: string)
			table.insert(deleted, path)
		end,
		isEcho = function()
			return false
		end,
		hash = function(s: string)
			return s
		end,
		isLocalEdit = function()
			return local_
		end,
	})
	local a = fakeInstance("A")
	local b = fakeInstance("B")
	watcher:track("src/A.luau", a)
	watcher:track("src/B.luau", b)

	a.Source = "theirs"
	a.signals.Source.Fire()
	task.wait(0.3)
	check("a collaborator's source edit is not sent", #sent == 0)
	local logged = false
	for _, line in logs do
		if line:find("changed by a collaborator, not written to disk", 1, true) then
			logged = true
		end
	end
	check("a collaborator's source edit is logged", logged)

	local_ = true
	a.Source = "mine"
	a.signals.Source.Fire()
	task.wait(0.3)
	check("my source edit is sent", #sent == 1 and sent[1] == "src/A.luau")

	local_ = false
	a.Source = "mine again"
	a.signals.Source.Fire()
	local_ = true
	task.wait(0.3)
	check("the origin check waits until the edit settles", #sent == 2)

	local_ = false
	b.Parent = nil
	b.AncestryChanged.Fire(b, nil)
	check("a collaborator's delete is still sent", #deleted == 1 and deleted[1] == "src/B.luau")
	b.Source = "later"
	b.signals.Source.Fire()
	task.wait(0.3)
	check("the script a collaborator removed is no longer watched", #sent == 2)

	local_ = true
	a.Parent = nil
	a.AncestryChanged.Fire(a, nil)
	check("my delete is sent", #deleted == 2 and deleted[2] == "src/A.luau")
	watcher:destroy()
end

do
	local renamed: { string } = {}
	local watcher = SourceWatcher.new({
		log = function() end,
		onEdit = function()
			return true
		end,
		onDelete = function() end,
		onRename = function(oldPath: string, newPath: string)
			table.insert(renamed, oldPath .. ">" .. newPath)
		end,
		resolvePath = function(instance: any)
			return "src/" .. instance.Name .. ".luau", "module_script"
		end,
		isEcho = function()
			return false
		end,
		hash = function(s: string)
			return s
		end,
		isLocalEdit = function()
			return false
		end,
	})
	local c = fakeInstance("C")
	watcher:track("src/C.luau", c)
	c.Name = "D"
	c.signals.Name.Fire()
	check("a collaborator's rename is still sent", renamed[1] == "src/C.luau>src/D.luau")
	watcher:destroy()
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
print("all edit origin checks passed")
