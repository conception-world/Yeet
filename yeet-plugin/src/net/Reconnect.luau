--!strict

-- Resilient WebSocket wrapper. Wraps net/Connection with exponential backoff
-- and session-resume bookkeeping: we remember the `session_id` the daemon
-- issued on `ProjectOpened` (or echoed on `Resumed`) and feed it into the
-- next `Hello` so the daemon can replay buffered deltas instead of forcing
-- a full bootstrap (E7).
--
-- Backoff: 1s, 2s, 4s, 8s, 16s, capped at 30s. The cap matters because
-- Studio reload-plugin cycles are typically 2-5 minutes — beyond 30s we
-- add noise without changing behavior.

local Connection = require(script.Parent.Connection)

-- Locally redeclared (types don't reliably cross `require` in strict mode).
export type Payload = { [string]: any }

type ConnectionHandle = {
	send: (self: ConnectionHandle, payload: Payload) -> boolean,
	close: (self: ConnectionHandle) -> (),
}

export type Handlers = {
	-- Fires once the WebSocket handshake completed AND the hello frame has
	-- been queued. `attempt` is 0 on first connect and >=1 on reconnects;
	-- `sessionId` is the id echoed back on the next ProjectOpened/Resumed.
	onOpen: ((attempt: number, sessionId: string?) -> ())?,
	onMessage: (Payload) -> (),
	onError: (string) -> (),
	-- Fires once per lost connection (daemon close, socket error or heartbeat
	-- timeout), never after close(). The Reconnect module retries afterwards.
	onClose: (() -> ())?,
	-- Fires before each retry sleep so the UI can display
	-- "reconnecting (attempt N in Xs)".
	onReconnecting: ((attempt: number, delaySec: number) -> ())?,
	-- Fires when the daemon sends `Resumed`; distinct from the cold-bootstrap
	-- `ProjectOpened`. The widget uses this to suppress TreeBuilder rebuilds.
	onResumed: ((sessionId: string, replayed: number) -> ())?,
	-- Fires after buffered plugin→daemon frames are flushed on (re)open, with
	-- the number flushed. Optional; the Widget logs a resync line so the user
	-- sees that edits made during the outage were re-sent (A6).
	onOutgoingFlush: ((count: number) -> ())?,
	-- Called on each (re)open to produce the hello payload. The caller owns
	-- the shape (e.g. `version`, `studio_snapshot`); we just inject
	-- `session_id` when one has been captured.
	buildHelloPayload: (sessionId: string?) -> Payload,
	-- Optional Connection-level options forwarded into every
	-- `Connection.connect` call (initial + reconnects). Today the
	-- only field is `skipHttpEnabledCheck`; future options should
	-- live here too so plumbing is one place to change.
	connectionOptions: { skipHttpEnabledCheck: boolean? }?,
	resolveUrl: ((currentUrl: string, resolved: (url: string?) -> ()) -> (() -> ())?)?,
}

export type Handle = {
	-- Returns true when the frame reached the socket or was buffered for a
	-- later flush (A6); false when it was dropped. Callers gate "sent"
	-- bookkeeping/logging on this (B10).
	send: (self: Handle, payload: Payload) -> boolean,
	close: (self: Handle) -> (),
	getSessionId: (self: Handle) -> string?,
	pendingCount: (self: Handle) -> number,
}

local BASE_BACKOFF_SEC = 1
local MAX_BACKOFF_SEC = 30
-- Heartbeat liveness probe. The plugin sends a Ping every HEARTBEAT_SEC;
-- the daemon replies with Pong. If the plugin doesn't hear a Pong within
-- HEARTBEAT_TIMEOUT_SEC, the connection is treated as dead and the
-- onClose callback fires — Reconnect's existing backoff/retry path
-- re-establishes a fresh connection. Without this a wedged WebSocket
-- (TCP socket alive, daemon process hung) could go undetected for
-- minutes until the kernel keepalive fires.
local HEARTBEAT_SEC = 30
local HEARTBEAT_TIMEOUT_SEC = 90
local OPEN_TIMEOUT_SEC = 5
local HELLO_TIMEOUT_SEC = 30
local OUTGOING_BUFFER_CAP = 4096
-- AVISO: keep at or below RATE_LIMIT_CAPACITY / RATE_LIMIT_PER_SEC in yeet-daemon/src/main.rs; the daemon throttles above them, and daemons before the throttle drop frames.
local SEND_BURST = 1000
local SEND_PER_SEC = 1000

local function isMutation(payload: Payload): boolean
	local kind = payload["type"]
	return kind == "file_changed" or kind == "file_created" or kind == "file_deleted" or kind == "file_renamed"
end

local Reconnect = {}

function Reconnect.run(url: string, handlers: Handlers): Handle
	local userClosed = false
	-- 0 on first attempt, incremented for every retry after an unintended close.
	local attempt = 0
	local sessionId: string? = nil
	local liveConn: ConnectionHandle? = nil
	local dialingConn: ConnectionHandle? = nil
	-- Heartbeat state. `heartbeatGen` is bumped on every (re)connect so
	-- old timer tasks from previous connections become silent no-ops once
	-- their generation no longer matches. `lastPongAt` is updated on
	-- every Pong arrival.
	local heartbeatGen = 0
	local connGen = 0
	local cancelResolve: (() -> ())? = nil
	local lastPongAt = 0
	local pingSeq: number = 0

	-- A6: outgoing buffer. Plugin→daemon frames have no resilience buffer
	-- (unlike the daemon's pending_deltas), so an edit made while the socket
	-- is transiently down (during backoff) used to be silently dropped. We
	-- queue the sync mutations here and flush them on the next open (resume or
	-- fresh handshake), so the daemon reconciles the plugin→daemon direction.
	local queue: { [number]: Payload } = {}
	local head = 1
	local tail = 0
	-- path -> index into the queue of that path's most recent frame. Lets
	-- us collapse consecutive file_changed for the same path (keep latest)
	-- without disturbing causal order across different paths or op types: a
	-- create/delete/rename recorded between two changes breaks the collapse.
	local lastIdx: { [string]: number } = {}
	local retried: { [Payload]: boolean } = {}
	local tokens = SEND_BURST
	local refilledAt = os.clock()
	local pumping = false

	local loseConnection: (gen: number) -> ()

	local function queueSize(): number
		return tail - head + 1
	end

	local function enqueue(payload: Payload)
		local kind = payload["type"]
		local path = payload["path"]
		if kind == "file_changed" and typeof(path) == "string" then
			local idx = lastIdx[path]
			if idx ~= nil and idx >= head then
				local prev = queue[idx]
				if prev ~= nil and prev["type"] == "file_changed" then
					queue[idx] = payload
					return
				end
			end
		end
		tail += 1
		queue[tail] = payload
		if typeof(path) == "string" then
			lastIdx[path] = tail
		end
		if kind == "file_renamed" then
			local oldPath = payload["old_path"]
			local newPath = payload["new_path"]
			if typeof(oldPath) == "string" then
				lastIdx[oldPath] = tail
			end
			if typeof(newPath) == "string" then
				lastIdx[newPath] = tail
			end
		end
		if queueSize() > OUTGOING_BUFFER_CAP then
			table.clear(queue)
			table.clear(lastIdx)
			head = 1
			tail = 0
			sessionId = nil
			handlers.onError(
				`outgoing buffer exceeded {OUTGOING_BUFFER_CAP} frames; dropped them, the next connect runs a full sync`
			)
			if liveConn ~= nil then
				task.defer(loseConnection, connGen)
			end
		end
	end

	local function resetQueueIfEmpty()
		if head > tail then
			head = 1
			tail = 0
			table.clear(lastIdx)
		end
	end

	local function keepOnlyMutations()
		local kept: { Payload } = {}
		for i = head, tail do
			local payload = queue[i]
			if payload ~= nil and isMutation(payload) then
				table.insert(kept, payload)
			end
		end
		table.clear(queue)
		table.clear(lastIdx)
		head = 1
		tail = 0
		for _, payload in kept do
			enqueue(payload)
		end
	end

	local function refill()
		local now = os.clock()
		tokens = math.min(SEND_BURST, tokens + (now - refilledAt) * SEND_PER_SEC)
		refilledAt = now
	end

	local function pump()
		if pumping then
			return
		end
		pumping = true
		task.spawn(function()
			while head <= tail and not userClosed do
				local conn = liveConn
				if conn == nil then
					break
				end
				refill()
				if tokens < 1 then
					task.wait((1 - tokens) / SEND_PER_SEC)
					continue
				end
				local payload = queue[head]
				queue[head] = nil
				head += 1
				tokens -= 1
				if not conn:send(payload) then
					if isMutation(payload) and not retried[payload] then
						retried[payload] = true
						head -= 1
						queue[head] = payload
					end
					break
				end
				retried[payload] = nil
			end
			resetQueueIfEmpty()
			pumping = false
		end)
	end

	local tryConnect: () -> ()

	local function scheduleReconnect()
		if userClosed then
			return
		end
		-- `attempt` was just incremented by the caller; display that as 1-indexed
		-- so users see "attempt 1" right after the first unexpected close.
		local exponent = attempt - 1
		local delay = math.min(MAX_BACKOFF_SEC, BASE_BACKOFF_SEC * (2 ^ exponent))
		if handlers.onReconnecting then
			handlers.onReconnecting(attempt, delay)
		end
		task.delay(delay, function()
			if userClosed then
				return
			end
			local resolve = handlers.resolveUrl
			if resolve == nil or attempt < 2 then
				tryConnect()
				return
			end
			local resolvedOnce = false
			cancelResolve = resolve(url, function(found: string?)
				if resolvedOnce or userClosed then
					return
				end
				resolvedOnce = true
				cancelResolve = nil
				if found ~= nil and found ~= "" then
					url = found
				end
				tryConnect()
			end)
		end)
	end

	function loseConnection(gen: number)
		if gen ~= connGen then
			return
		end
		connGen += 1
		heartbeatGen += 1
		local dead = liveConn or dialingConn
		liveConn = nil
		dialingConn = nil
		keepOnlyMutations()
		if dead ~= nil then
			pcall(function()
				dead:close()
			end)
		end
		if handlers.onClose ~= nil then
			handlers.onClose()
		end
		if not userClosed then
			attempt += 1
			scheduleReconnect()
		end
	end

	tryConnect = function()
		local thisAttempt = attempt
		connGen += 1
		local myConnGen = connGen
		local awaitingFirstFrame = true
		local conn: ConnectionHandle? = nil
		conn = Connection.connect(url, {
			onOpen = function()
				local current = conn
				if myConnGen ~= connGen or current == nil then
					return
				end
				dialingConn = nil
				liveConn = current
				local payload = handlers.buildHelloPayload(sessionId)
				refill()
				tokens -= 1
				current:send(payload)
				-- A6: flush edits buffered while the socket was down, right
				-- after the Hello so they ride the same (resumed or fresh)
				-- session.
				local flushed = queueSize()
				pump()
				if flushed > 0 and handlers.onOutgoingFlush ~= nil then
					handlers.onOutgoingFlush(flushed)
				end
				task.delay(HELLO_TIMEOUT_SEC, function()
					if myConnGen == connGen and awaitingFirstFrame and not userClosed then
						handlers.onError(`daemon did not answer the hello within {HELLO_TIMEOUT_SEC} s`)
						loseConnection(myConnGen)
					end
				end)
				-- Arm the heartbeat for this connection. Bumping the gen
				-- invalidates any previous-connection timer task that
				-- might still be sleeping. Seed lastPongAt to "now" so
				-- the timeout window opens fresh.
				heartbeatGen += 1
				local myGen = heartbeatGen
				lastPongAt = os.clock()
				task.spawn(function()
					-- Wait BEFORE sending the first ping. This avoids
					-- racing the daemon's auth dance: right after Hello
					-- the daemon may send `auth_challenge` and read the
					-- next frame expecting `pair_request`. If our first
					-- ping arrives before the plugin has a chance to
					-- dispatch the challenge → reply, the daemon bails
					-- ("expected PairRequest, got Ping"). Waiting one
					-- HEARTBEAT_SEC interval gives auth + pair time to
					-- complete first; the timeout window is unaffected
					-- because we seeded `lastPongAt = os.clock()` above.
					while heartbeatGen == myGen and not userClosed do
						task.wait(HEARTBEAT_SEC)
						if heartbeatGen ~= myGen or userClosed then
							return
						end
						local socket = liveConn
						if socket == nil then
							return
						end
						pingSeq += 1
						socket:send({ type = "ping", seq = pingSeq })
						if (os.clock() - lastPongAt) > HEARTBEAT_TIMEOUT_SEC then
							-- No pong within the window; treat the
							-- WebSocket as wedged and force a close.
							-- The Connection's onClose handler will
							-- bump `attempt` and schedule a reconnect.
							handlers.onError(string.format(
								"heartbeat timeout: no pong in %ds",
								HEARTBEAT_TIMEOUT_SEC
							))
							loseConnection(myConnGen)
							return
						end
					end
				end)
				if handlers.onOpen ~= nil then
					handlers.onOpen(thisAttempt, sessionId)
				end
			end,
			onMessage = function(payload: Payload)
				if myConnGen ~= connGen then
					return
				end
				awaitingFirstFrame = false
				-- Intercept for session tracking; never drop the frame, even
				-- if we didn't understand the id shape.
				local kind = payload["type"]
				if kind == "project_opened" then
					attempt = 0
					local sid = payload["session_id"]
					if typeof(sid) == "string" then
						sessionId = sid
					end
				elseif kind == "resumed" then
					attempt = 0
					local sid = payload["session_id"]
					if typeof(sid) == "string" then
						sessionId = sid
					end
					if handlers.onResumed ~= nil then
						local replayed = payload["replayed"]
						local count: number = if typeof(replayed) == "number" then replayed else 0
						handlers.onResumed(sessionId :: string, count)
					end
				elseif kind == "pong" then
					-- Heartbeat reply. Update the watchdog timestamp and
					-- swallow the frame — downstream handlers don't care
					-- about pongs.
					lastPongAt = os.clock()
					return
				end
				handlers.onMessage(payload)
			end,
			onError = function(err: string)
				if myConnGen ~= connGen then
					return
				end
				handlers.onError(err)
			end,
			onClose = function()
				loseConnection(myConnGen)
			end,
		}, handlers.connectionOptions)
		if conn == nil then
			-- Connection.connect already surfaced the error via onError. Treat
			-- as a failed open: bump attempt and back off like a normal close.
			if myConnGen == connGen and not userClosed then
				connGen += 1
				attempt += 1
				scheduleReconnect()
			end
			return
		end
		if myConnGen ~= connGen then
			local stale = conn
			pcall(function()
				stale:close()
			end)
			return
		end
		if liveConn ~= conn then
			dialingConn = conn
		end
		task.delay(OPEN_TIMEOUT_SEC, function()
			if myConnGen == connGen and liveConn == nil and not userClosed then
				handlers.onError(`daemon did not accept the connection within {OPEN_TIMEOUT_SEC} s`)
				loseConnection(myConnGen)
			end
		end)
	end

	tryConnect()

	local handle: Handle
	handle = {
		send = function(_self: Handle, payload: Payload): boolean
			if userClosed then
				handlers.onError("send after close")
				return false
			end
			if liveConn == nil and not isMutation(payload) then
				handlers.onError("send while disconnected")
				return false
			end
			enqueue(payload)
			if liveConn ~= nil then
				pump()
			end
			return true
		end,
		close = function(_self: Handle)
			userClosed = true
			connGen += 1
			heartbeatGen += 1
			local cancel = cancelResolve
			cancelResolve = nil
			if cancel ~= nil then
				cancel()
			end
			local conn = liveConn or dialingConn
			liveConn = nil
			dialingConn = nil
			table.clear(queue)
			table.clear(lastIdx)
			head = 1
			tail = 0
			if conn ~= nil then
				conn:close()
			end
		end,
		getSessionId = function(_self: Handle): string?
			return sessionId
		end,
		pendingCount = function(_self: Handle): number
			local count = 0
			for i = head, tail do
				local payload = queue[i]
				if payload ~= nil and isMutation(payload) then
					count += 1
				end
			end
			return count
		end,
	}
	return handle
end

return Reconnect
