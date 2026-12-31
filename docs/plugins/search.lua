-- permissions: search, network, data, ui
-- version: 1.1
-- update: https://raw.githubusercontent.com/Power2All/nanotorrent/master/docs/plugins/search.lua
--
-- Torrent search: the indexes ticked under Configure - public torrent sites,
-- and a Torznab server (Jackett or Prowlarr) for whatever else you have set
-- up there - each an engine of its own in the Search window, so it can be
-- asked alone or with the others.
--
-- Each index is an entry in INDEXES below: its name, the Search window's
-- categories it can narrow to (and how it spells them), and the function that
-- asks it. A site that changes its pages breaks its entry, not the others,
-- and the `update:` line above brings the fixed copy through Check for
-- updates.
--
-- Two of the sites are read from their search pages (AniRena only without an
-- API key). A page
-- is a stranger's text, so it is read with regex_captures, which runs in
-- linear time whatever it is given, and split into rows with plain `find`
-- rather than Lua patterns.

local UA = { ["User-Agent"] = "NanoTorrent" }

-- Announced in magnet links built from an info hash, beside the DHT, which
-- finds peers without them.
local TRACKERS = {
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://open.demonii.com:1337/announce",
}

-- ---- helpers ----------------------------------------------------------------

-- Percent-encoded, as a query string wants it.
local function encode(text)
    return (text:gsub("[^%w%-_%.~]", function(c)
        return string.format("%%%02X", c:byte())
    end))
end

local function magnet(hash, name)
    local link = "magnet:?xt=urn:btih:" .. hash .. "&dn=" .. encode(name)
    for _, tracker in ipairs(TRACKERS) do
        link = link .. "&tr=" .. encode(tracker)
    end
    return link
end

-- The entities a title on a web page can hold.
local function unescape(text)
    return (text:gsub("&quot;", '"'):gsub("&#0?39;", "'"):gsub("&lt;", "<"):gsub("&gt;", ">"):gsub("&amp;", "&"))
end

-- Seconds since 1970 for a UTC date: the days-from-civil count, so no
-- calendar library is needed.
local function epoch(y, m, d, hh, mm, ss)
    if m <= 2 then
        y = y - 1
    end
    local era = (y >= 0 and y or y - 399) // 400
    local yoe = y - era * 400
    local doy = (153 * ((m + 9) % 12) + 2) // 5 + d - 1
    local days = era * 146097 + yoe * 365 + yoe // 4 - yoe // 100 + doy - 719468
    return days * 86400 + hh * 3600 + mm * 60 + ss
end

local MONTHS = { Jan = 1, Feb = 2, Mar = 3, Apr = 4, May = 5, Jun = 6, Jul = 7, Aug = 8, Sep = 9, Oct = 10, Nov = 11, Dec = 12 }

-- An RSS date, "Tue, 29 Dec 2026 20:10:20 -0000", as seconds since 1970, or 0.
local function rss_date(text)
    local p = regex_captures("(\\d{1,2}) ([A-Z][a-z]{2}) (\\d{4}) (\\d{2}):(\\d{2}):(\\d{2})", text or "")
    if #p == 0 or not MONTHS[p[3]] then
        return 0
    end
    return epoch(tonumber(p[4]), MONTHS[p[3]], tonumber(p[2]), tonumber(p[5]), tonumber(p[6]), tonumber(p[7]))
end

-- An ISO date, "2026-08-22T11:33:57Z", as seconds since 1970, or 0.
local function iso_date(text)
    local p = regex_captures("^(\\d{4})-(\\d{2})-(\\d{2})T(\\d{2}):(\\d{2}):(\\d{2})", text or "")
    if #p == 0 then
        return 0
    end
    return epoch(tonumber(p[2]), tonumber(p[3]), tonumber(p[4]), tonumber(p[5]), tonumber(p[6]), tonumber(p[7]))
end

-- The body at `url`, or nil - logged with the index it was for.
local function fetch(index, url)
    local reply = http_request({ url = url, headers = UA })
    if not reply.ok then
        log("search: " .. index .. ": " .. (reply.error ~= "" and reply.error or ("HTTP " .. reply.status)))
        return nil
    end
    return reply.body
end

-- Each piece of `html` from `start` to the next `</tr>`.
local function rows_from(html, start)
    local rows, at = {}, 1
    while true do
        local from = html:find(start, at, true)
        if not from then
            return rows
        end
        local to = html:find("</tr>", from, true) or #html
        rows[#rows + 1] = html:sub(from, to)
        at = to + 1
    end
end

-- The first element of `node` named `tag`, or nil.
local function child(node, tag)
    for _, c in ipairs(node.children or {}) do
        if c.tag == tag then
            return c
        end
    end
    return nil
end

-- A field the Internet Archive sometimes sends as a list.
local function first(value)
    if type(value) == "table" then
        return value[1]
    end
    return value
end

-- An index's own settings, from the form behind its gear under Configure, by
-- field id.
local function setting(id)
    return data_get(id) or ""
end

-- ---- AniRena ------------------------------------------------------------------
-- Read through its API when an API key is set under its gear, and from its
-- search pages otherwise - or when the API cannot be asked. The API is
-- documented in AniRena's API.md: the key is exchanged for a bearer token,
-- which is reused until it runs out.

local ANIRENA = "https://www.anirena.com"

-- A JSON string: quoted, with quotes, backslashes and control characters
-- escaped. The search body is a handful of fields, and this is all of JSON
-- it needs.
local function json_string(text)
    return '"' .. (text:gsub('[%c"\\]', function(c)
        return string.format("\\u%04x", c:byte())
    end)) .. '"'
end

-- The bearer token, and the moment (now()) it should no longer be used.
local anirena_token, anirena_until = nil, 0

-- A token from the API key, or nil - logged - when the key is refused.
local function anirena_login()
    anirena_token = nil
    local reply = http_request({
        url = ANIRENA .. "/api/v1/auth/token",
        method = "POST",
        headers = { ["User-Agent"] = "NanoTorrent", ["Authorization"] = "ApiKey " .. setting("anirena_key") },
    })
    local answer = reply.ok and parse_json(reply.body)
    if type(answer) ~= "table" or type(answer.token) ~= "string" then
        log("search: AniRena: no API token (" .. (reply.error ~= "" and reply.error or ("HTTP " .. reply.status))
            .. ") - reading its search pages instead")
        return nil
    end
    anirena_token = answer.token
    -- A minute early, so a long search does not run past it.
    anirena_until = now() + (tonumber(answer.expires_in) or 3600) - 60
    return anirena_token
end

local function anirena_search_page(token, body)
    return http_request({
        url = ANIRENA .. "/api/v1/torrents/search",
        method = "POST",
        body = body,
        headers = {
            ["User-Agent"] = "NanoTorrent",
            ["Content-Type"] = "application/json",
            ["Authorization"] = "Bearer " .. token,
        },
    })
end

-- Through the API, up to three pages of 100: true or false as search_results
-- last said, or nil when the API could not be asked at all.
local function anirena_api(query, filter)
    for page = 1, 3 do
        local token = (anirena_token and now() < anirena_until) and anirena_token or anirena_login()
        if not token then
            return nil
        end
        local body = '{"q":' .. json_string(query)
        if filter then
            body = body .. ',"category":' .. json_string(filter[1])
            if filter[2] then
                body = body .. ',"sub_category":' .. json_string(filter[2])
            end
        end
        body = body .. ',"per_page":100,"page":' .. page .. "}"

        local reply = anirena_search_page(token, body)
        if reply.status == 401 then
            -- The token ran out early, or the key changed: once more with a
            -- new one, as the API asks.
            token = anirena_login()
            if not token then
                return nil
            end
            reply = anirena_search_page(token, body)
        end
        local answer = reply.ok and parse_json(reply.body)
        if type(answer) ~= "table" or type(answer.torrents) ~= "table" then
            log("search: AniRena API: " .. (reply.error ~= "" and reply.error or ("HTTP " .. reply.status)))
            if page == 1 then
                return nil
            end
            return true
        end

        local rows = {}
        for _, r in ipairs(answer.torrents) do
            -- The id goes into links, so it is held to what an id looks like.
            if type(r) == "table" and type(r.id) == "string" and #regex_captures("^[0-9a-fA-F-]+$", r.id) > 0
                and type(r.title) == "string" then
                local seeds, leechers = tonumber(r.seeders) or -1, tonumber(r.leechers) or -1
                -- The best any tracker has seen: AniRena's own, or an outside one.
                if r.ext_known then
                    seeds = math.max(seeds, tonumber(r.ext_seeders) or -1)
                    leechers = math.max(leechers, tonumber(r.ext_leechers) or -1)
                end
                local magnet = type(r.magnet) == "string" and r.magnet:sub(1, 8) == "magnet:?" and r.magnet
                rows[#rows + 1] = {
                    name = r.title,
                    link = magnet or (ANIRENA .. "/torrents/" .. r.id .. ".torrent"),
                    size = r.size_fmt or -1,
                    seeds = seeds,
                    leechers = leechers,
                    desc_link = ANIRENA .. "/torrent/" .. r.id,
                    pub_date = tonumber(r.created_at_unix) or 0,
                }
            end
        end
        if not search_results(rows) then
            return false
        end
        if page >= (tonumber(answer.total_pages) or 1) then
            return true
        end
    end
    return true
end

-- Its search pages, newest first, up to three of 100. Each row has the
-- torrent's id, date, size, seeds and leechers, and the .torrent is a plain
-- download. Dead torrents are left out, as the site leaves them.
local function anirena_pages(query, filter)
    local category = ""
    if filter then
        category = "&cat=" .. filter[1] .. (filter[2] and ("&sub=" .. filter[2]) or "")
    end
    for page = 1, 3 do
        local body = fetch("AniRena", ANIRENA .. "/?q=" .. encode(query) .. category .. "&per_page=100&page=" .. page)
        if not body then
            return true
        end
        local rows = {}
        for _, row in ipairs(rows_from(body, "<tr data-torrent-id=")) do
            local id = regex_captures("^<tr data-torrent-id=\"([0-9a-fA-F-]+)\"", row)
            local name = regex_captures("class=\"tl-torrent-name[^\"]*\"[^>]*>([^<]+)</a>", row)
            if #id > 0 and #name > 0 then
                local one = function(pattern)
                    return regex_captures(pattern, row)[2]
                end
                rows[#rows + 1] = {
                    name = unescape(name[2]),
                    link = ANIRENA .. "/torrents/" .. id[2] .. ".torrent",
                    size = one("<td class=\"col-size[^\"]*\">([^<]+)</td>") or -1,
                    seeds = tonumber(one("<td class=\"col-se\"><span class=\"tl-se\">(\\d+)</span>")) or -1,
                    leechers = tonumber(one("<td class=\"col-le\"><span class=\"tl-le\">(\\d+)</span>")) or -1,
                    desc_link = ANIRENA .. "/torrent/" .. id[2],
                    pub_date = tonumber(one("data-created-ts=\"(\\d+)\"")) or 0,
                }
            end
        end
        if not search_results(rows) then
            return false
        end
        if #rows < 100 then
            return true
        end
    end
    return true
end

-- ---- the indexes ------------------------------------------------------------
-- Each `search(query, filter)` gets the site's own spelling of the category
-- (nil for all) and returns false once the user has stopped the search.

local INDEXES = {
    {
        id = "piratebay",
        name = "The Pirate Bay",
        -- apibay's category numbers; a comma list is several at once.
        categories = {
            books = "601,102", games = "400", movies = "201,202,207,209,211", music = "100",
            pictures = "603", software = "300", tv = "205,208,212",
        },
        -- The JSON API thepiratebay.org's own pages use: up to 100 results.
        search = function(query, filter)
            local body = fetch("The Pirate Bay", "https://apibay.org/q.php?q=" .. encode(query) .. (filter and ("&cat=" .. filter) or ""))
            if not body then
                return true
            end
            local rows = {}
            for _, r in ipairs(parse_json(body) or {}) do
                -- "No results returned" comes back as one row with id 0.
                if type(r) == "table" and r.id ~= "0" and r.info_hash and r.name then
                    rows[#rows + 1] = {
                        name = r.name,
                        link = magnet(r.info_hash, r.name),
                        size = tonumber(r.size) or -1,
                        seeds = tonumber(r.seeders) or -1,
                        leechers = tonumber(r.leechers) or -1,
                        desc_link = "https://thepiratebay.org/description.php?id=" .. r.id,
                        pub_date = tonumber(r.added) or 0,
                    }
                end
            end
            return search_results(rows)
        end,
    },
    {
        id = "limetorrents",
        name = "LimeTorrents",
        categories = { anime = "anime", games = "games", movies = "movies", music = "music", software = "applications", tv = "tv" },
        -- Its search pages, best seeded first, up to four of them. Each row
        -- links the info hash, which is all a magnet link needs.
        search = function(query, filter)
            local site = "https://www.limetorrents.fun"
            local words = encode(query):gsub("%%20", "-")
            for page = 1, 4 do
                local body = fetch("LimeTorrents", site .. "/search/" .. (filter or "all") .. "/" .. words .. "/seeds/" .. page .. "/")
                if not body then
                    return true
                end
                local rows = {}
                for _, row in ipairs(rows_from(body, "<tr")) do
                    local hash = regex_captures("/torrent/([0-9A-Fa-f]{40})\\.torrent", row)
                    local title = regex_captures("<a href=\"(/[^\"]+\\.html)\">([^<]+)</a>", row)
                    if #hash > 0 and #title > 0 then
                        local counts = regex_captures(
                            "<td class=\"tdnormal\">([^<]+)</td><td class=\"tdseed\">([^<]*)</td><td class=\"tdleech\">([^<]*)</td>",
                            row
                        )
                        local number = function(i)
                            return counts[i] and tonumber((counts[i]:gsub(",", ""))) or -1
                        end
                        local name = unescape(title[3])
                        rows[#rows + 1] = {
                            name = name,
                            link = magnet(hash[2], name),
                            size = counts[2] or -1,
                            seeds = number(3),
                            leechers = number(4),
                            desc_link = site .. title[2],
                        }
                    end
                end
                -- Twenty to a full page; fewer was the last.
                if not search_results(rows) then
                    return false
                end
                if #rows < 20 then
                    return true
                end
            end
            return true
        end,
    },
    {
        id = "torrentscsv",
        name = "Torrents.csv",
        -- An open database of torrents seen on the DHT. No categories, so it
        -- only answers a search in all of them.
        categories = {},
        search = function(query)
            local body = fetch("Torrents.csv", "https://torrents-csv.com/service/search?size=100&q=" .. encode(query))
            if not body then
                return true
            end
            local rows = {}
            for _, r in ipairs((parse_json(body) or {}).torrents or {}) do
                if type(r) == "table" and r.infohash and r.name then
                    rows[#rows + 1] = {
                        name = r.name,
                        link = magnet(r.infohash, r.name),
                        size = r.size_bytes or -1,
                        seeds = r.seeders or -1,
                        leechers = r.leechers or -1,
                        desc_link = "https://torrents-csv.com/search?q=" .. encode(query),
                        pub_date = r.created_unix or 0,
                    }
                end
            end
            return search_results(rows)
        end,
    },
    {
        id = "internetarchive",
        name = "Internet Archive",
        -- Its media types. Films, music, books and software free to share,
        -- nearly all with a torrent whose web seeds are the Archive's own
        -- servers - so a result downloads with nobody else sharing it, and
        -- there are no seed counts to show.
        categories = { books = "texts", movies = "movies", music = "(audio OR etree)", pictures = "image", software = "software" },
        search = function(query, filter)
            local q = "(" .. query .. ") AND btih:*" .. (filter and (" AND mediatype:" .. filter) or "")
            for page = 1, 3 do
                local body = fetch("Internet Archive", "https://archive.org/advancedsearch.php?q=" .. encode(q)
                    .. "&fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=item_size&fl%5B%5D=publicdate"
                    .. "&rows=100&page=" .. page .. "&output=json")
                if not body then
                    return true
                end
                local docs = ((parse_json(body) or {}).response or {}).docs or {}
                local rows = {}
                for _, doc in ipairs(docs) do
                    local id = first(doc.identifier)
                    if type(id) == "string" and id ~= "" then
                        rows[#rows + 1] = {
                            name = first(doc.title) or id,
                            link = "https://archive.org/download/" .. encode(id) .. "/" .. encode(id) .. "_archive.torrent",
                            size = tonumber(first(doc.item_size)) or -1,
                            desc_link = "https://archive.org/details/" .. encode(id),
                            pub_date = iso_date(first(doc.publicdate)),
                        }
                    end
                end
                if not search_results(rows) then
                    return false
                end
                if #docs < 100 then
                    return true
                end
            end
            return true
        end,
    },
    {
        id = "yts",
        name = "YTS",
        -- Films only. Each quality of a film is its own torrent, so its own
        -- result. Up to three pages of 50 films.
        categories = { movies = "movies" },
        search = function(query)
            for page = 1, 3 do
                -- Where YTS says its API lives now; the film pages it links
                -- stay on its site.
                local body = fetch("YTS", "https://movies-api.accel.li/api/v2/list_movies.json?query_term=" .. encode(query)
                    .. "&limit=50&page=" .. page)
                if not body then
                    return true
                end
                local movies = ((parse_json(body) or {}).data or {}).movies or {}
                local rows = {}
                for _, movie in ipairs(movies) do
                    local title = movie.title_long or movie.title or ""
                    for _, t in ipairs(movie.torrents or {}) do
                        if t.hash and title ~= "" then
                            local name = title .. " [" .. (t.quality or "?") .. (t.type and (" " .. t.type) or "") .. "]"
                            rows[#rows + 1] = {
                                name = name,
                                link = magnet(t.hash, name .. " [YTS]"),
                                size = t.size_bytes or t.size or -1,
                                seeds = t.seeds or -1,
                                leechers = t.peers or -1,
                                desc_link = movie.url or "",
                                pub_date = t.date_uploaded_unix or 0,
                            }
                        end
                    end
                end
                if not search_results(rows) then
                    return false
                end
                if #movies < 50 then
                    return true
                end
            end
            return true
        end,
    },
    {
        id = "nyaa",
        name = "Nyaa",
        -- Anime, and East Asian music, books and software. Live action is both
        -- films and TV there.
        categories = { anime = "1_0", books = "3_0", movies = "4_0", music = "2_0", pictures = "5_0", software = "6_0", tv = "4_0" },
        -- The RSS feed its search pages offer: up to 75 results, with seeds,
        -- leechers and size.
        search = function(query, filter)
            local body = fetch("Nyaa", "https://nyaa.si/?page=rss&f=0&c=" .. (filter or "0_0") .. "&q=" .. encode(query))
            local channel = body and child(parse_xml(body) or {}, "channel")
            if not channel then
                return true
            end
            local rows = {}
            for _, item in ipairs(channel.children or {}) do
                if item.tag == "item" then
                    local f = {}
                    for _, c in ipairs(item.children or {}) do
                        f[c.tag] = c.text
                    end
                    if f.title and f.link then
                        rows[#rows + 1] = {
                            name = f.title,
                            link = f.link,
                            size = f.size or -1,
                            seeds = tonumber(f.seeders) or -1,
                            leechers = tonumber(f.leechers) or -1,
                            desc_link = f.guid or "",
                            pub_date = rss_date(f.pubDate),
                        }
                    end
                end
            end
            return search_results(rows)
        end,
    },
    {
        id = "anirena",
        name = "AniRena",
        -- Its category, and sub-category where one fits better.
        categories = {
            anime = { "anime" }, books = { "literature" }, games = { "software", "game" }, movies = { "live" },
            music = { "audio" }, pictures = { "pictures" }, software = { "software" }, tv = { "live" },
        },
        -- An API key from the API Key section of your AniRena profile. Optional:
        -- without one its search pages are read, which hold the same torrents.
        settings = function()
            return { { id = "anirena_key", label = t("apikey"), hint = t("anirena_key_hint") } }
        end,
        search = function(query, filter)
            if setting("anirena_key") ~= "" then
                local done = anirena_api(query, filter)
                if done ~= nil then
                    return done
                end
            end
            return anirena_pages(query, filter)
        end,
    },
    {
        id = "torznab",
        name = "Torznab (Jackett, Prowlarr)",
        -- Its own form, behind the gear after its checkbox.
        settings = function()
            return {
                { id = "url", label = t("url"), hint = t("url_hint") },
                { id = "apikey", label = t("apikey") },
            }
        end,
        -- Torznab's own category numbers. Pictures has none.
        categories = { anime = "5070", books = "7000", games = "1000,4050", movies = "2000", music = "3000", software = "4000", tv = "5000" },
        -- A Torznab server - Jackett or Prowlarr, usually on this machine -
        -- which asks whichever indexers you have set up there.
        search = function(query, filter)
            local server, key = setting("url"), setting("apikey")
            if server == "" then
                log("search: Torznab: no server address - set it under Configure")
                return true
            end
            local url = server .. (server:find("?", 1, true) and "&" or "?") .. "t=search&q=" .. encode(query)
            if key ~= "" then
                url = url .. "&apikey=" .. encode(key)
            end
            if filter then
                url = url .. "&cat=" .. filter
            end
            local body = fetch("Torznab", url)
            local feed = body and parse_xml(body)
            local channel = feed and child(feed, "channel")
            if not channel then
                return true
            end
            local rows = {}
            for _, item in ipairs(channel.children or {}) do
                if item.tag == "item" then
                    -- Seeds, peers and the magnet link are in
                    -- <torznab:attr name="..." value="..."/> beside the RSS fields.
                    local attrs, text = {}, {}
                    for _, c in ipairs(item.children or {}) do
                        if c.tag:match("attr$") and c.attrs and c.attrs.name then
                            attrs[c.attrs.name] = c.attrs.value
                        else
                            text[c.tag] = c.text
                        end
                    end
                    local link = attrs.magneturl or text.link or ""
                    if link ~= "" then
                        local seeds, peers = tonumber(attrs.seeders), tonumber(attrs.peers)
                        rows[#rows + 1] = {
                            name = text.title or "",
                            link = link,
                            size = tonumber(text.size) or tonumber(attrs.size) or -1,
                            seeds = seeds or -1,
                            -- Torznab's peers count the seeds in them.
                            leechers = (peers and seeds) and math.max(peers - seeds, 0) or -1,
                            desc_link = text.comments or "",
                        }
                    end
                end
            end
            return search_results(rows)
        end,
    },
}

-- ---- which are switched on ----------------------------------------------------

-- Every site until Configure says otherwise; Torznab only once it is ticked,
-- since it needs a server address first.
local function load_switched_on()
    local on = {}
    local saved = data_get("indexes")
    if saved == nil then
        for _, index in ipairs(INDEXES) do
            on[index.id] = index.id ~= "torznab"
        end
    else
        for id in saved:gmatch("[^,]+") do
            on[id] = true
        end
    end
    return on
end

local switched_on = load_switched_on()

-- Offer each switched-on index as an engine, with the categories it can
-- narrow to.
local function offer()
    local engines = {}
    for _, index in ipairs(INDEXES) do
        if switched_on[index.id] then
            local categories = {}
            for category in pairs(index.categories) do
                categories[#categories + 1] = category
            end
            table.sort(categories)
            engines[#engines + 1] = { id = index.id, title = index.name, categories = categories }
        end
    end
    search_engines(engines)
end

function on_session_start()
    -- A magnifier.
    ui_icon("M7 2a5 5 0 1 1 0 10A5 5 0 0 1 7 2z M7 4a3 3 0 1 0 0 6 3 3 0 0 0 0-6z M10.5 11.5l1.5-1.5 3 3-1.5 1.5z")
    ui_configurable(true)
    offer()
end

local BY_ID = {}
for _, index in ipairs(INDEXES) do
    BY_ID[index.id] = index
end

-- The window asks one engine at a time, and says which; it only asks one
-- that offered the category. A search the user stops says so through
-- search_results, which is all the index needs to know.
function on_search(query, category, id)
    local index = BY_ID[id]
    if index then
        index.search(query, index.categories[category])
    end
end

-- The checkboxes as last left: kept while an index's own form is up, so
-- coming back from it does not undo what was ticked.
local ticked = nil

local function show_indexes()
    local fields = {}
    for _, index in ipairs(INDEXES) do
        local on = ticked and ticked[index.id] == "1" or (not ticked and switched_on[index.id])
        fields[#fields + 1] = {
            id = index.id, kind = "check", label = index.name, value = on and "1" or "",
            configure = index.settings ~= nil,
        }
    end
    ui_form("settings", t("settings"), fields)
end

function on_ui_configure()
    ticked = nil
    show_indexes()
    ui_show()
end

-- The gear after an index: its own settings, in place of the list.
function on_ui_form_configure(form, id, values)
    local index = BY_ID[id]
    if not index or not index.settings then
        return
    end
    ticked = values
    local fields = index.settings()
    for _, field in ipairs(fields) do
        field.value = setting(field.id)
    end
    ui_form(id, index.name, fields)
end

function on_ui_form(id, values)
    local index = BY_ID[id]
    if index then
        -- An index's settings: kept, then back to the list as it was left.
        for _, field in ipairs(index.settings()) do
            data_set(field.id, ((values[field.id] or ""):match("^%s*(.-)%s*$")))
        end
        -- A token made from a key that has just changed is no longer the user's.
        anirena_token = nil
        return show_indexes()
    end
    local ids = {}
    for _, each in ipairs(INDEXES) do
        switched_on[each.id] = values[each.id] == "1"
        if switched_on[each.id] then
            ids[#ids + 1] = each.id
        end
    end
    data_set("indexes", table.concat(ids, ","))
    ticked = nil
    ui_form_close()
    offer()
end

function on_ui_form_cancel(id)
    if BY_ID[id] then
        return show_indexes()
    end
    ticked = nil
    ui_form_close()
end
