--!strict

export type Sources = {
	scriptEditor: any?,
	selection: any?,
	changeHistory: any?,
	now: () -> number,
	othersPresent: (() -> boolean)?,
}

local LOCAL_WINDOW_SEC = 5
local SELECTION_WINDOW_SEC = 60

local EditOrigin = {}
EditOrigin.__index = EditOrigin

type self = {
	sources: Sources,
	lastDocChange: { [Instance]: number },
	lastSelected: { [Instance]: number },
	lastLocalAction: number,
	connections: { RBXScriptConnection },
}

export type EditOrigin = typeof(setmetatable({} :: self, EditOrigin))

function EditOrigin.teamCreateDetected(): boolean
	local ok, jobId = pcall(function()
		return game.JobId
	end)
	return ok and typeof(jobId) == "string" and jobId ~= ""
end

function EditOrigin.new(sources: Sources): EditOrigin
	local self = setmetatable({
		sources = sources,
		lastDocChange = setmetatable({}, { __mode = "k" }) :: any,
		lastSelected = setmetatable({}, { __mode = "k" }) :: any,
		lastLocalAction = -math.huge,
		connections = {},
	}, EditOrigin)

	local function listen(signal: any, handler: (...any) -> ())
		local ok, connection = pcall(function()
			return signal:Connect(handler)
		end)
		if ok and connection ~= nil then
			table.insert(self.connections, connection)
		end
	end

	local scriptEditor = sources.scriptEditor
	if scriptEditor ~= nil then
		listen(scriptEditor.TextDocumentDidChange, function(document: any)
			local ok, script = pcall(function()
				return document:GetScript()
			end)
			if ok and script ~= nil then
				self.lastDocChange[script] = sources.now()
			end
		end)
	end

	local selection = sources.selection
	if selection ~= nil then
		local function stampSelection()
			local stamp = sources.now()
			local ok, selected = pcall(function()
				return selection:Get()
			end)
			if ok then
				for _, instance in selected do
					self.lastSelected[instance] = stamp
				end
			end
		end
		stampSelection()
		listen(selection.SelectionChanged, stampSelection)
	end

	local changeHistory = sources.changeHistory
	if changeHistory ~= nil then
		local function markLocal()
			self.lastLocalAction = sources.now()
		end
		listen(changeHistory.OnUndo, markLocal)
		listen(changeHistory.OnRedo, markLocal)
		listen(changeHistory.OnRecordingStarted, markLocal)
		listen(changeHistory.OnRecordingFinished, markLocal)
	end

	return self
end

local function recent(stamp: number?, now: number, window: number): boolean
	return stamp ~= nil and now - stamp <= window
end

function EditOrigin.isLocal(self: EditOrigin, instance: Instance): boolean
	local othersPresent = self.sources.othersPresent
	if othersPresent ~= nil and not othersPresent() then
		return true
	end
	local now = self.sources.now()
	if
		recent(self.lastLocalAction, now, LOCAL_WINDOW_SEC)
		or recent(self.lastDocChange[instance], now, LOCAL_WINDOW_SEC)
	then
		return true
	end
	local selectedNow: { [Instance]: boolean } = {}
	local selection = self.sources.selection
	if selection ~= nil then
		local ok, selected = pcall(function()
			return selection:Get()
		end)
		if ok then
			for _, item in selected do
				selectedNow[item] = true
			end
		end
	end
	local node: Instance? = instance
	while node ~= nil do
		if selectedNow[node] or recent(self.lastSelected[node], now, SELECTION_WINDOW_SEC) then
			return true
		end
		node = node.Parent
	end
	return false
end

function EditOrigin.destroy(self: EditOrigin)
	for _, connection in self.connections do
		connection:Disconnect()
	end
	table.clear(self.connections)
end

return EditOrigin
