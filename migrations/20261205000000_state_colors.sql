/* New in 0.4.9.

   ui.state_colors   colour each torrent's text by its state - green while
                     downloading, blue while seeding, grey when stopped,
                     purple once finished - as qBittorrent's "Use different
                     text colours for torrent states" does (issue #44). On by
                     default, as it is there. */

INSERT INTO setting (key, value, default_value)
SELECT 'ui.state_colors', NULL, 'true'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'ui.state_colors');
