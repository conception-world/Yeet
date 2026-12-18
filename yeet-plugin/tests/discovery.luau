local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

local SLOT_LIMIT = 4
local DEAD_PORT_SETTLE_SEC = 2.0
local LIVE_PORT = 34881

local slotsInUse = 1

local fakeConnection = {
	connect = function(url: string, handlers: any)
		if slotsInUse >= SLOT_LIMIT then
			handlers.onError("CreateWebStreamClient failed: too many clients")
			return nil
		end
		slotsInUse += 1
		local port = tonumber(string.match(url, ":(%d+)$"))
		local released = false
		local function release()
			if not released then
				released = true
				slotsInUse -= 1
			end
		end
		local closedByCaller = false
		if port == LIVE_PORT then
			task.delay(0.01, function()
				if not closedByCaller then
					handlers.onOpen()
				end
			end)
		else
			task.delay(DEAD_PORT_SETTLE_SEC, function()
				release()
				if not closedByCaller then
					handlers.onError("ws error [56]: refused")
					handlers.onClose()
				end
			end)
		end
		return {
			send = function(_self, payload)
				if payload.type == "hello" and port == LIVE_PORT then
					task.defer(handlers.onMessage, {
						type = "daemon_info",
						daemon_id = "abc",
						project_name = "Game",
						port = LIVE_PORT,
					})
				end
				return true
			end,
			close = function(_self)
				closedByCaller = true
				if port == LIVE_PORT then
					release()
				end
			end,
		}
	end,
}

local env = setmetatable({
	task = task,
	require = function()
		return fakeConnection
	end,
	script = { Parent = { Connection = {} } },
}, { __index = getfenv() })
local Discovery = luau.load(fs.readFile("src/net/Discovery.luau"), { debugName = "Discovery", environment = env })()

local function scan(options)
	local entries = nil
	local started = os.clock()
	Discovery.scan(options, function(found)
		entries = found
	end)
	while entries == nil do
		task.wait(0.02)
	end
	return entries, os.clock() - started
end

do
	local entries, elapsed = scan({
		preferredPorts = { LIVE_PORT },
		stopWhen = function(entry)
			return entry.daemonId == "abc"
		end,
	})
	local ok = #entries == 1 and entries[1].port == LIVE_PORT and elapsed < 1
	print((if ok then "ok   " else "FAIL ") .. `remembered port answers first and the scan stops ({string.format("%.2f", elapsed)} s)`)
	if not ok then
		error("preferred port scan was slow or wrong")
	end
	task.wait(DEAD_PORT_SETTLE_SEC + 0.2)
end

local result = nil
local started = os.clock()
Discovery.scan({ reservedClients = 1 }, function(entries)
	result = entries
end)
while result == nil do
	task.wait(0.1)
end
local elapsed = os.clock() - started
local ok = #result == 1 and result[1].port == LIVE_PORT
print((if ok then "ok   " else "FAIL ") .. `last port in the window is found with one client reserved ({string.format("%.1f", elapsed)} s)`)
if not ok then
	error(`found {#result} daemon(s)`)
end
