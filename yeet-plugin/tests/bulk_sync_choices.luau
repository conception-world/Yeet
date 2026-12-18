local fs = require("@lune/fs")
local luau = require("@lune/luau")

local Choices = luau.load(fs.readFile("src/ui/BulkSyncChoices.luau"), { debugName = "BulkSyncChoices" })()
local SIDE = Choices.CHANGED_SIDE_FIELD

local failures = 0
local function check(name: string, ok: boolean)
	print((if ok then "ok   " else "FAIL ") .. name)
	if not ok then
		failures += 1
	end
end

local function entry(status: string, side: string?)
	local e = { path = "src/A.luau", status = status }
	if side ~= nil then
		e[SIDE] = side
	end
	return e
end

local function defaultAction(status: string, side: string?)
	local choice = Choices.defaultChoice(entry(status, side))
	if choice == nil then
		return nil
	end
	return Choices.actionFor(status, choice)
end

check("modified, Studio changed: keep Studio", defaultAction("modified", "studio") == "keep_studio")
check("modified, disk changed: keep disk", defaultAction("modified", "disk") == "keep_ide")
check("modified, both changed: no default", defaultAction("modified", "both") == nil)
check("modified, unknown side: no default", defaultAction("modified", "unknown") == nil)
check("modified, old daemon without the field: no default", defaultAction("modified", nil) == nil)
check("studio only, created in Studio: push to disk", defaultAction("studio_only", "studio") == "push_to_ide")
check("studio only, deleted on disk: no default, the user picks", defaultAction("studio_only", "disk") == nil)
check("ide only, created on disk: pull to Studio", defaultAction("ide_only", "disk") == "pull_to_studio")
check("ide only, deleted in Studio: no default, the user picks", defaultAction("ide_only", "studio") == nil)
check("ide only, unknown side: no default", defaultAction("ide_only", nil) == nil)
check("ignore never deletes an ide only file", Choices.actionFor("ide_only", "ignore") == "skip")
check("ignore never deletes a studio only file", Choices.actionFor("studio_only", "ignore") == "skip")
check("ignore on modified skips", Choices.actionFor("modified", "ignore") == "skip")
check("an unrecognized side value is unknown", Choices.changedSide(entry("modified", "sideways")) == "unknown")

local safe = Choices.autoResolutions({
	{ path = "a", status = "modified", [SIDE] = "studio" },
	{ path = "b", status = "ide_only", [SIDE] = "disk" },
	{ path = "c", status = "studio_only", [SIDE] = "studio" },
})
check("auto-confirm applies rows where one side changed", safe ~= nil and #safe == 3 and safe[2].action == "pull_to_studio")
check("auto-confirm refuses a conflict", Choices.autoResolutions({ { path = "a", status = "modified", [SIDE] = "both" } }) == nil)
check("auto-confirm refuses rows from an old daemon", Choices.autoResolutions({ { path = "a", status = "modified" } }) == nil)
check(
	"auto-confirm refuses a deletion",
	Choices.autoResolutions({ { path = "a", status = "ide_only", [SIDE] = "studio" } }) == nil
)

check("resolve all as Studio keeps a modified row on Studio", Choices.bulkChoice("modified", "studio") == "studio")
check("resolve all as Studio pushes a Studio only row to disk", Choices.bulkChoice("studio_only", "studio") == "studio")
check("resolve all as Studio never deletes an ide only file", Choices.bulkChoice("ide_only", "studio") == nil)
check("resolve all as IDE never deletes a studio only script", Choices.bulkChoice("studio_only", "ide") == nil)
check("resolve all as IDE pulls an ide only file", Choices.bulkChoice("ide_only", "ide") == "ide")
check("resolve all as Ignore skips every row", Choices.bulkChoice("ide_only", "ignore") == "ignore")

check("an ide only file whose base Studio never had reads missing in Studio", Choices.sideText(entry("ide_only", "studio")) == "missing in Studio")
check("an ide only file of unknown history reads only on disk", Choices.sideText(entry("ide_only", "unknown")) == "only on disk")
check("a studio only script deleted on disk reads missing on disk", Choices.sideText(entry("studio_only", "disk")) == "missing on disk")
check("a studio only script of unknown history reads only in Studio", Choices.sideText(entry("studio_only", nil)) == "only in Studio")
check("a modified file changed in Studio says so", Choices.sideText(entry("modified", "studio")) == "changed in Studio")
check("a modified file of unknown history asks for a side", Choices.sideText(entry("modified", "unknown")) == "pick a side")

if failures > 0 then
	error(`{failures} check(s) failed`)
end
