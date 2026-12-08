local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

type Conn = { url: string, handlers: any, closed: boolean, sent: { any } }

local function loadReconnect(connections: { Conn })
	local fakeConnection = {
		connect = function(url: string, handlers: any)
			local conn: Conn = { url = url, handlers = handlers, closed = false, sent = {} }
			table.insert(connections, conn)
			return {
				send = function(_self, payload)
					table.insert(conn.sent, payload)
					return true
				end,
				close = function(_self)
					conn.closed = true
				end,
			}
		end,
	}
	local source = fs.readFile("src/net/Reconnect.luau")
	local env = setmetatable({
		task = task,
		require = function(_target)
			return fakeConnection
		end,
		script = { Parent = { Connection = {} } },
	}, { __index = getfenv() })
	return luau.load(source, { debugName = "Reconnect", environment = env })()
end

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

local function handlers(log: { string }, overrides: { [string]: any }?)
	local h = {
		onMessage = function() end,
		onError = function(e)
			table.insert(log, "error:" .. e)
		end,
		onClose = function()
			table.insert(log, "close")
		end,
		onReconnecting = function(attempt)
			table.insert(log, "reconnecting:" .. attempt)
		end,
		buildHelloPayload = function()
			return { type = "hello" }
		end,
	}
	for k, v in overrides or {} do
		h[k] = v
	end
	return h
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local Reconnect = loadReconnect(conns)
	local handle = Reconnect.run("ws://a", handlers(log))
	conns[1].handlers.onError("ws error [56]: refused")
	conns[1].handlers.onClose()
	check("error-then-close counts as one loss", #log == 3 and log[2] == "close" and log[3] == "reconnecting:1")
	task.wait(1.2)
	check("reconnects after error", #conns == 2)
	conns[1].handlers.onClose()
	conns[1].handlers.onMessage({ type = "project_opened", session_id = "stale" })
	check("stale connection callbacks ignored", #log == 3 and handle:getSessionId() == nil)
	handle:close()
	conns[2].handlers.onClose()
	check("close() does not fire onClose or retry", #log == 3)
	task.wait(1.2)
	check("no reconnect after close()", #conns == 2)
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local Reconnect = loadReconnect(conns)
	local resolves = 0
	Reconnect.run("ws://old", handlers(log, {
		resolveUrl = function(current, resolved)
			resolves += 1
			table.insert(log, "resolve:" .. current)
			resolved("ws://new")
		end,
	}))
	conns[1].handlers.onClose()
	task.wait(1.2)
	check("first retry reuses the url", #conns == 2 and conns[2].url == "ws://old" and resolves == 0)
	conns[2].handlers.onClose()
	task.wait(2.2)
	check("later retry rediscovers the url", #conns == 3 and conns[3].url == "ws://new" and resolves == 1)
	conns[3].handlers.onOpen()
	conns[3].handlers.onMessage({ type = "project_opened", session_id = "s1" })
	conns[3].handlers.onClose()
	task.wait(1.2)
	check("session resets backoff and keeps new url", #conns == 4 and conns[4].url == "ws://new")
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local Reconnect = loadReconnect(conns)
	local cancelled = false
	local handle = Reconnect.run("ws://old", handlers(log, {
		resolveUrl = function()
			return function()
				cancelled = true
			end
		end,
	}))
	conns[1].handlers.onClose()
	task.wait(1.2)
	conns[2].handlers.onClose()
	task.wait(2.2)
	handle:close()
	check("close() cancels an in-flight rediscovery", cancelled and #conns == 2)
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
print("all reconnect checks passed")
