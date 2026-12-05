/* New in 0.4.9.

   ui.state_color.*   the text colour for torrents in each state, when
                      ui.state_colors is on: #rrggbb, or empty for the built-in
                      one (which differs between the light and dark themes).
                      All empty by default. */

INSERT INTO setting (key, value, default_value)
SELECT k, NULL, '' FROM (
    SELECT 'ui.state_color.downloading' AS k UNION ALL
    SELECT 'ui.state_color.seeding' UNION ALL
    SELECT 'ui.state_color.completed' UNION ALL
    SELECT 'ui.state_color.stopped' UNION ALL
    SELECT 'ui.state_color.checking' UNION ALL
    SELECT 'ui.state_color.error'
)
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = k);
