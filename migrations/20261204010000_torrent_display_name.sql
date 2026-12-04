/* A torrent's own name, as the user renamed it (Rename in the context menu,
   the web interface, or qBittorrent's torrents/rename). NULL is the name in
   the torrent's metadata. Only what the list shows: the info dict, and with it
   the info hash and the files' paths inside the torrent, are not touched. */

ALTER TABLE torrent ADD COLUMN display_name TEXT;
