local fs = require("@lune/fs")
local luau = require("@lune/luau")

local function signal()
	local listeners = {}
	return {
		Connect = function(_self, fn)
			table.insert(listeners, fn)
		end,
		Fire = function(...)
			for _, fn in listeners do
				fn(...)
			end
		end,
	}
end

local socket = {
	Opened = signal(),
	MessageReceived = signal(),
	Error = signal(),
	Closed = signal(),
	closeCalls = 0,
}
function socket.Close(self)
	self.closeCalls += 1
end

local httpService = {
	HttpEnabled = true,
	CreateWebStreamClient = function()
		return socket
	end,
}

local env = setmetatable({
	game = {
		GetService = function()
			return httpService
		end,
	},
	Enum = { WebStreamClientType = { WebSocket = "WebSocket" } },
}, { __index = getfenv() })
local Connection = luau.load(fs.readFile("src/net/Connection.luau"), { debugName = "Connection", environment = env })()

local closes, errors = 0, 0
Connection.connect("ws://x", {
	onMessage = function() end,
	onError = function()
		errors += 1
	end,
	onClose = function()
		closes += 1
	end,
})

socket.Error.Fire(56, "connection refused")

local ok = errors == 1 and closes == 1 and socket.closeCalls == 1
print((if ok then "ok   " else "FAIL ") .. "socket error closes the client and reports one loss")
if not ok then
	error(`errors={errors} closes={closes} closeCalls={socket.closeCalls}`)
end
