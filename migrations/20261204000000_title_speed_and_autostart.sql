/* Settings new in 0.4.8, each off or at today's behaviour by default.

   ui.speed_in_title   the download and upload speed in front of the window
                       title (and the web interface's tab title), as
                       qBittorrent's "Show speed in title bar" does.
   ui.autostart        start NanoTorrent when the user logs in. The setting is
                       the source of truth: the login item (a registry Run
                       value, an XDG autostart file, a LaunchAgent) is written
                       or removed to match it at every start and on every save.
   ui.startup_window   how a start at login shows itself: normal, minimized,
                       or tray - in the notification area only. */

INSERT INTO setting (key, value, default_value)
SELECT 'ui.speed_in_title', NULL, 'false'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'ui.speed_in_title');

INSERT INTO setting (key, value, default_value)
SELECT 'ui.autostart', NULL, 'false'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'ui.autostart');

INSERT INTO setting (key, value, default_value)
SELECT 'ui.startup_window', NULL, 'normal'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'ui.startup_window');
