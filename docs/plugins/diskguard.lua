-- permissions: read, control, notify, data, ui
--
-- Disk guard: pauses downloads when the disk they save to is nearly full, and
-- starts them again once there is room.
--
-- The Lua example. It does in Lua what the Rhai examples do in Rhai - the host
-- functions, the handlers and the permissions are the same in both languages -
-- so it is also the place to see how a Rhai idiom reads in Lua:
--
--   #{ id: "x" }      becomes  { id = "x" }
--   [1, 2, 3]         becomes  { 1, 2, 3 }       (and counts from 1)
--   ()                becomes  nil
--   s + "x"           becomes  s .. "x"
--
-- Only what it paused is resumed. A torrent you paused yourself stays paused.

-- How much free space to keep, in megabytes. Configure changes it.
local floor_mb = tonumber(data_get("floor_mb")) or 2048

-- Resume only once there is a quarter more than the floor, so a disk hovering
-- at the line does not pause and resume the same torrent every tick.
local HEADROOM = 1.25

local MB = 1024 * 1024

-- What this plugin paused, kept between restarts so a reboot while the disk is
-- full does not strand anything.
local paused_by_me = {}
for hash in (data_get("paused") or ""):gmatch("[^,]+") do
    paused_by_me[hash] = true
end

local function remember()
    local hashes = {}
    for hash in pairs(paused_by_me) do
        hashes[#hashes + 1] = hash
    end
    table.sort(hashes)
    data_set("paused", table.concat(hashes, ","))
end

local function count(set)
    local n = 0
    for _ in pairs(set) do
        n = n + 1
    end
    return n
end

local function show_status()
    ui_status(t("status", tostring(floor_mb), tostring(count(paused_by_me))))
end

function on_session_start()
    -- A hard drive with a downward arrow.
    ui_icon("M2 9h12v4H2z M8 2v5 M5 4l3 3 3-3")
    ui_window(t("title"))
    ui_configurable(true)
    -- Every thirty seconds: a download can fill a lot of disk in a minute.
    tick_every(30)
    show_status()
end

function on_tick()
    local floor = floor_mb * MB
    local here = {}
    local stopped = {}

    for _, torrent in ipairs(torrents()) do
        here[torrent.hash] = torrent
        -- free_space is nil when the disk cannot be asked. That is "do not
        -- know", not "full": pausing everything because a stat failed would be
        -- worse than the disk filling.
        local free = free_space(torrent.hash)
        if free ~= nil and free < floor and not torrent.paused and torrent.remaining > 0 then
            if pause(torrent.hash) then
                paused_by_me[torrent.hash] = true
                stopped[#stopped + 1] = torrent.name
            end
        end
    end

    local started = 0
    for hash in pairs(paused_by_me) do
        if here[hash] == nil then
            -- Removed since: nothing to resume.
            paused_by_me[hash] = nil
        else
            local free = free_space(hash)
            if free ~= nil and free >= floor * HEADROOM then
                resume(hash)
                paused_by_me[hash] = nil
                started = started + 1
            end
        end
    end

    if #stopped > 0 then
        notify(t("title"), t("paused_body", tostring(#stopped), stopped[1]))
        log("paused " .. table.concat(stopped, ", ") .. ": under " .. floor_mb .. " MB free")
    end
    if started > 0 then
        notify(t("title"), t("resumed_body", tostring(started)))
    end
    if #stopped > 0 or started > 0 then
        remember()
    end
    show_status()
end

function on_ui_configure()
    ui_form("settings", t("settings"), {
        { id = "floor_mb", label = t("floor"), kind = "number", value = tostring(floor_mb), hint = t("floor_hint") },
    })
    ui_show()
end

function on_ui_form(id, values)
    -- A blank or nonsensical entry keeps the old value rather than setting the
    -- floor to nothing, which would switch the guard off without saying so.
    local wanted = tonumber(values.floor_mb)
    if wanted ~= nil and wanted >= 1 then
        floor_mb = math.floor(wanted)
        data_set("floor_mb", floor_mb)
    end
    ui_form_close()
    show_status()
end

function on_ui_form_cancel(id)
    ui_form_close()
end
