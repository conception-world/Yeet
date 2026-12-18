local fs = require("@lune/fs")
local luau = require("@lune/luau")
local task = require("@lune/task")

type Conn = { url: string, handlers: any, closed: boolean, sent: { any }, failNext: boolean }

local function loadReconnect(connections: { Conn })
	local fakeConnection = {
		connect = function(url: string, handlers: any)
			local conn: Conn = { url = url, handlers = handlers, closed = false, sent = {}, failNext = false }
			table.insert(connections, conn)
			return {
				send = function(_self, payload)
					if conn.failNext then
						conn.failNext = false
						return false
					end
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
	local handle = Reconnect.run("ws://old", handlers(log, {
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
	handle:close()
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

local function contains(log: { string }, needle: string): boolean
	for _, line in log do
		if string.find(line, needle, 1, true) ~= nil then
			return true
		end
	end
	return false
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local handle = loadReconnect(conns).run("ws://a", handlers(log))
	local buffered = handle:send({ type = "file_changed", path = "a", content = "1" })
	check("edit while dialing is buffered", buffered and #conns[1].sent == 0 and handle:pendingCount() == 1)
	handle:send({ type = "file_changed", path = "a", content = "2" })
	check("non-mutation while dialing is refused", not handle:send({ type = "file_applied", path = "a" }))
	conns[1].handlers.onOpen()
	task.wait()
	local sent = conns[1].sent
	check("hello goes first, then the latest buffered edit", #sent == 2 and sent[1].type == "hello" and sent[2].content == "2")
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local handle = loadReconnect(conns).run("ws://a", handlers(log))
	conns[1].handlers.onOpen()
	for i = 1, 1500 do
		handle:send({ type = "file_changed", path = "p" .. i, content = tostring(i) })
	end
	local immediate = #conns[1].sent
	task.wait(1)
	local sent = conns[1].sent
	local ordered = #sent == 1501
	for i = 2, #sent do
		if sent[i].content ~= tostring(i - 1) then
			ordered = false
		end
	end
	check(`a burst is paced under the daemon limit ({immediate} sent at once)`, immediate < 1200)
	check("a paced burst is sent in order", ordered)
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local handle = loadReconnect(conns).run("ws://a", handlers(log))
	conns[1].handlers.onOpen()
	conns[1].failNext = true
	handle:send({ type = "file_changed", path = "a", content = "x" })
	check("a failed send keeps the edit", handle:pendingCount() == 1)
	conns[1].handlers.onClose()
	task.wait(1.2)
	conns[2].handlers.onOpen()
	task.wait()
	check("the kept edit is sent after reconnect", #conns[2].sent == 2 and conns[2].sent[2].content == "x")
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local handle = loadReconnect(conns).run("ws://a", handlers(log))
	task.wait(5.3)
	check("a socket that never opens times out and retries", contains(log, "did not accept") and contains(log, "reconnecting:1") and conns[1].closed)
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local handle = loadReconnect(conns).run("ws://a", handlers(log))
	conns[1].handlers.onOpen()
	task.wait(10.3)
	check("a slow daemon gets more than 10 s to answer the hello", not contains(log, "did not answer the hello"))
	task.wait(20)
	check("a daemon that never answers the hello times out", contains(log, "did not answer the hello") and contains(log, "reconnecting:1"))
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local handle = loadReconnect(conns).run("ws://a", handlers(log))
	conns[1].handlers.onOpen()
	conns[1].handlers.onMessage({ type = "auth_challenge" })
	task.wait(30.3)
	check("any daemon frame satisfies the hello timeout", not contains(log, "did not answer the hello"))
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local hellos: { string } = {}
	local handle = loadReconnect(conns).run(
		"ws://a",
		handlers(log, {
			buildHelloPayload = function(sessionId: string?)
				table.insert(hellos, sessionId or "none")
				return { type = "hello", session_id = sessionId }
			end,
		})
	)
	conns[1].handlers.onOpen()
	conns[1].handlers.onMessage({ type = "project_opened", session_id = "s1" })
	conns[1].handlers.onClose()
	for i = 1, 4100 do
		handle:send({ type = "file_created", path = "p" .. i, content = "x" })
	end
	check("an overflowing queue is emptied instead of keeping a partial history", handle:pendingCount() == 3)
	check("an overflowing queue forgets the session", handle:getSessionId() == nil)
	task.wait(1.2)
	conns[2].handlers.onOpen()
	check("after an overflow the next hello is a full handshake", hellos[2] == "none")
	handle:close()
end

do
	local conns: { Conn } = {}
	local log: { string } = {}
	local hellos: { string } = {}
	local handle = loadReconnect(conns).run(
		"ws://a",
		handlers(log, {
			buildHelloPayload = function(sessionId: string?)
				table.insert(hellos, sessionId or "none")
				return { type = "hello", session_id = sessionId }
			end,
		})
	)
	conns[1].handlers.onOpen()
	conns[1].handlers.onMessage({ type = "resumed", session_id = "s1", replayed = 0 })
	for i = 1, 5200 do
		handle:send({ type = "file_created", path = "p" .. i, content = "x" })
	end
	task.wait()
	check("an overflow while connected drops the connection", conns[1].closed)
	task.wait(1.2)
	if conns[2] ~= nil then
		conns[2].handlers.onOpen()
	end
	check("and reconnects with a full handshake", hellos[2] == "none")
	handle:close()
end

if failures > 0 then
	error(`{failures} check(s) failed`)
end
print("all reconnect checks passed")
