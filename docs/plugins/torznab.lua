-- permissions: search, network, data, ui
-- version: 1.0
--
-- Torznab search: a search engine for the Search window, asking a Torznab
-- server - Jackett or Prowlarr, usually on this machine - which in turn asks
-- whichever indexers you have set up there.
--
-- The example of a search engine: `search_engine` once, `on_search` to answer,
-- `search_results` for each page of rows, and its answer to know when to stop.
-- Set the server's address and API key under Configure first.

-- Torznab's own category numbers for the Search window's categories. Pictures
-- has none, so this engine does not offer it.
local CATEGORIES = {
    anime = "5070",
    books = "7000",
    games = "1000,4050",
    movies = "2000",
    music = "3000",
    software = "4000",
    tv = "5000",
}

local url = data_get("url") or ""
local apikey = data_get("apikey") or ""

-- Percent-encoded, as a query string wants it.
local function encode(text)
    return (text:gsub("[^%w%-_%.~]", function(c)
        return string.format("%%%02X", c:byte())
    end))
end

local function show_status()
    ui_status(url == "" and t("not_set") or url)
end

function on_session_start()
    -- A magnifier.
    ui_icon("M7 2a5 5 0 1 1 0 10A5 5 0 0 1 7 2z M7 4a3 3 0 1 0 0 6 3 3 0 0 0 0-6z M10.5 11.5l1.5-1.5 3 3-1.5 1.5z")
    ui_window(t("title"))
    ui_configurable(true)
    local offered = {}
    for name in pairs(CATEGORIES) do
        offered[#offered + 1] = name
    end
    search_engine(t("title"), offered)
    show_status()
end

-- One child of an element by tag, or nil.
local function child(node, tag)
    for _, c in ipairs(node.children or {}) do
        if c.tag == tag then
            return c
        end
    end
    return nil
end

-- A result out of one <item>. Torznab puts seeds, peers and the magnet link in
-- <torznab:attr name="..." value="..."/> elements beside the RSS ones.
local function result(item)
    local attrs = {}
    for _, c in ipairs(item.children or {}) do
        if c.tag:match("attr$") and c.attrs and c.attrs.name then
            attrs[c.attrs.name] = c.attrs.value
        end
    end
    local text = function(tag)
        local c = child(item, tag)
        return c and c.text or ""
    end
    local link = attrs.magneturl or text("link")
    if link == "" then
        return nil
    end
    local seeds = tonumber(attrs.seeders)
    local peers = tonumber(attrs.peers)
    return {
        name = text("title"),
        link = link,
        size = tonumber(text("size")) or tonumber(attrs.size) or -1,
        seeds = seeds or -1,
        -- Torznab's peers count the seeds in them.
        leechers = (peers and seeds) and math.max(peers - seeds, 0) or -1,
        desc_link = text("comments"),
    }
end

function on_search(query, category)
    if url == "" then
        log("torznab: no server set - Configure it first")
        return
    end
    local ask = url .. (url:find("?", 1, true) and "&" or "?") .. "t=search&q=" .. encode(query)
    if apikey ~= "" then
        ask = ask .. "&apikey=" .. encode(apikey)
    end
    if CATEGORIES[category] then
        ask = ask .. "&cat=" .. CATEGORIES[category]
    end
    local reply = http_get(ask)
    if not reply.ok then
        log("torznab: " .. (reply.error ~= "" and reply.error or ("HTTP " .. reply.status)))
        return
    end
    local feed = parse_xml(reply.body)
    local channel = feed and child(feed, "channel")
    if not channel then
        log("torznab: the answer was not a Torznab feed")
        return
    end
    local rows = {}
    for _, c in ipairs(channel.children or {}) do
        if c.tag == "item" then
            rows[#rows + 1] = result(c)
        end
    end
    search_results(rows)
end

function on_ui_configure()
    ui_form("settings", t("settings"), {
        { id = "url", label = t("url"), value = url, hint = t("url_hint") },
        { id = "apikey", label = t("apikey"), value = apikey },
    })
    ui_show()
end

function on_ui_form(id, values)
    url = (values.url or ""):match("^%s*(.-)%s*$")
    apikey = (values.apikey or ""):match("^%s*(.-)%s*$")
    data_set("url", url)
    data_set("apikey", apikey)
    ui_form_close()
    show_status()
end

function on_ui_form_cancel(id)
    ui_form_close()
end
