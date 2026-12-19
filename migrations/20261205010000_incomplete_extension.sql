/* New in 0.4.9.

   downloads.incomplete_extension   ".!nT" on the end of a file's name until it
                                    is complete, as qBittorrent's "Append .!qB
                                    extension to incomplete files" (issue #43).
                                    Off by default, as it is there. */

INSERT INTO setting (key, value, default_value)
SELECT 'downloads.incomplete_extension', NULL, 'false'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'downloads.incomplete_extension');
