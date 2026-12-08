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

local Reconnect = {}

function Reconnect.run(url: string, handlers: Handlers): Handle
	local userClosed = false
	-- 0 on first attempt, incremented for every retry after an unintended close.
	local attempt = 0
	local sessionId: string? = nil
	local currentConn: ConnectionHandle? = nil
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
	local OUTGOING_BUFFER_CAP = 4096
	local outgoingBuffer: { Payload } = {}
	-- path -> index into outgoingBuffer of that path's most recent frame. Lets
	-- us collapse consecutive file_changed for the same path (keep latest)
	-- without disturbing causal order across different paths or op types: a
	-- create/delete/rename recorded between two changes breaks the collapse.
	local outgoingLastIdx: { [string]: number } = {}
	local outgoingOverflowWarned = false

	local function enqueueOutgoing(payload: Payload)
		local kind = payload["type"]
		local path = payload["path"]
		if kind == "file_changed" and typeof(path) == "string" then
			local idx = outgoingLastIdx[path]
			if idx ~= nil then
				local prev = outgoingBuffer[idx]
				if prev ~= nil and prev["type"] == "file_changed" then
					-- Same path, previous op also a plain change, nothing else
					-- touched this path since → keep only the latest content.
					outgoingBuffer[idx] = payload
					return
				end
			end
		end
		table.insert(outgoingBuffer, payload)
		local newIdx = #outgoingBuffer
		if typeof(path) == "string" then
			outgoingLastIdx[path] = newIdx
		end
		if kind == "file_renamed" then
			local oldPath = payload["old_path"]
			local newPath = payload["new_path"]
			if typeof(oldPath) == "string" then
				outgoingLastIdx[oldPath] = newIdx
			end
			if typeof(newPath) == "string" then
				outgoingLastIdx[newPath] = newIdx
			end
		end
		if #outgoingBuffer > OUTGOING_BUFFER_CAP then
			-- Bound memory across a long outage: drop the oldest frame and
			-- clear the index map so later enqueues simply append (correctness
			-- holds; we only lose the O(1) collapse for the overflow tail).
			table.remove(outgoingBuffer, 1)
			table.clear(outgoingLastIdx)
			if not outgoingOverflowWarned then
				outgoingOverflowWarned = true
				handlers.onError(
					`outgoing buffer exceeded {OUTGOING_BUFFER_CAP} frames; dropping oldest edits`
				)
			end
		end
	end

	local function flushOutgoing(conn: ConnectionHandle)
		if #outgoingBuffer == 0 then
			return
		end
		local pending = outgoingBuffer
		outgoingBuffer = {}
		table.clear(outgoingLastIdx)
		outgoingOverflowWarned = false
		for _, payload in pending do
			conn:send(payload)
		end
		local notify = handlers.onOutgoingFlush
		if notify ~= nil then
			notify(#pending)
		end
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

	local function loseConnection(gen: number)
		if gen ~= connGen then
			return
		end
		connGen += 1
		heartbeatGen += 1
		local dead = currentConn
		currentConn = nil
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
		-- `conn` must exist before `onOpen` can use it. Connection.connect
		-- returns synchronously and Opened fires async, so the assignment
		-- below races safely ahead of any callback.
		local conn: ConnectionHandle? = Connection.connect(url, {
			onOpen = function()
				if myConnGen ~= connGen then
					return
				end
				local current = currentConn
				if current == nil then
					return
				end
				local payload = handlers.buildHelloPayload(sessionId)
				current:send(payload)
				-- A6: flush edits buffered while the socket was down, right
				-- after the Hello so they ride the same (resumed or fresh)
				-- session. `current` is the raw Connection handle, so this
				-- bypasses Handle.send's re-buffering.
				flushOutgoing(current)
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
						local socket = currentConn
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
			pcall(function()
				conn:close()
			end)
			return
		end
		currentConn = conn
	end

	tryConnect()

	local handle: Handle
	handle = {
		send = function(_self: Handle, payload: Payload): boolean
			local conn = currentConn
			if conn ~= nil then
				return conn:send(payload)
			end
			-- Socket is down (transient close during backoff). Buffer the
			-- plugin→daemon sync mutations so an edit made in the gap isn't
			-- dropped (A6); the flush happens on the next open. Non-mutation
			-- frames are request-scoped or regenerated on open, so they keep
			-- the report-and-drop behavior.
			local kind = payload["type"]
			local isMutation = kind == "file_changed"
				or kind == "file_created"
				or kind == "file_deleted"
				or kind == "file_renamed"
			if not userClosed and isMutation then
				enqueueOutgoing(payload)
				-- Buffered → deferred success (flushed on the next open).
				return true
			end
			handlers.onError("send while disconnected")
			return false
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
			local conn = currentConn
			currentConn = nil
			-- Drop buffered edits: the session is over and they would never
			-- flush (scheduleReconnect/tryConnect are gated on userClosed).
			outgoingBuffer = {}
			table.clear(outgoingLastIdx)
			if conn ~= nil then
				conn:close()
			end
		end,
		getSessionId = function(_self: Handle): string?
			return sessionId
		end,
	}
	return handle
end

return Reconnect
