--!strict

export type Choice = "studio" | "ide" | "ignore"
export type Action =
	"skip"
	| "keep_studio"
	| "keep_ide"
	| "push_to_ide"
	| "delete_from_studio"
	| "pull_to_studio"
	| "delete_from_ide"
export type ChangedSide = "studio" | "disk" | "both" | "unknown"
export type Resolution = { path: string, action: Action }
type Entry = { path: string, status: string }

local BulkSyncChoices = {}

-- AVISO: must match the BulkSyncEntry field name in yeet-daemon/src/protocol.rs.
BulkSyncChoices.CHANGED_SIDE_FIELD = "changed_side"

function BulkSyncChoices.changedSide(entry: Entry): ChangedSide
	local side = (entry :: any)[BulkSyncChoices.CHANGED_SIDE_FIELD]
	if side == "studio" or side == "disk" or side == "both" then
		return side
	end
	return "unknown"
end

local SIDE_TEXT: { [string]: { [ChangedSide]: string } } = {
	modified = {
		studio = "changed in Studio",
		disk = "changed on disk",
		both = "changed on both sides",
		unknown = "pick a side",
	},
	studio_only = {
		studio = "new in Studio",
		disk = "missing on disk",
		both = "changed in Studio, missing on disk",
		unknown = "only in Studio",
	},
	ide_only = {
		studio = "missing in Studio",
		disk = "new on disk",
		both = "changed on disk, missing in Studio",
		unknown = "only on disk",
	},
}

function BulkSyncChoices.sideText(entry: Entry): string
	local side = BulkSyncChoices.changedSide(entry)
	local byStatus = SIDE_TEXT[entry.status]
	if byStatus == nil then
		return "pick a side"
	end
	return byStatus[side]
end

function BulkSyncChoices.actionFor(status: string, choice: Choice): Action
	if choice == "ignore" then
		return "skip"
	end
	local studioWins = choice == "studio"
	if status == "modified" then
		if studioWins then
			return "keep_studio"
		end
		return "keep_ide"
	elseif status == "studio_only" then
		if studioWins then
			return "push_to_ide"
		end
		return "delete_from_studio"
	elseif status == "ide_only" then
		if studioWins then
			return "delete_from_ide"
		end
		return "pull_to_studio"
	end
	return "skip"
end

function BulkSyncChoices.isDestructive(action: Action): boolean
	return action == "delete_from_studio" or action == "delete_from_ide"
end

function BulkSyncChoices.bulkChoice(status: string, choice: Choice): Choice?
	if BulkSyncChoices.isDestructive(BulkSyncChoices.actionFor(status, choice)) then
		return nil
	end
	return choice
end

function BulkSyncChoices.defaultChoice(entry: Entry): Choice?
	local side = BulkSyncChoices.changedSide(entry)
	local choice: Choice
	if side == "studio" then
		choice = "studio"
	elseif side == "disk" then
		choice = "ide"
	else
		return nil
	end
	if BulkSyncChoices.isDestructive(BulkSyncChoices.actionFor(entry.status, choice)) then
		return nil
	end
	return choice
end

function BulkSyncChoices.autoResolutions(entries: { Entry }): { Resolution }?
	local out: { Resolution } = {}
	for _, entry in entries do
		local choice: Choice? = BulkSyncChoices.defaultChoice(entry)
		if choice == nil then
			return nil
		end
		local action: Action = BulkSyncChoices.actionFor(entry.status, choice :: Choice)
		if BulkSyncChoices.isDestructive(action) then
			return nil
		end
		local resolution: Resolution = { path = entry.path, action = action }
		table.insert(out, resolution)
	end
	return out
end

return BulkSyncChoices
