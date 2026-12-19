/* New in 0.4.9.

   0.4.8 stored the defaults of ui.startup_window and ui.renderer as bare
   words, where every setting is JSON: 'normal', not '"normal"'. Reading them
   failed with a warning and fell back to an empty value, so the web
   interface's Preferences showed no choice selected for either until one was
   saved. A value someone saved was always written as JSON, so only the
   defaults - and a value still equal to the bare word - need it. */

UPDATE setting SET default_value = '"normal"' WHERE key = 'ui.startup_window' AND default_value = 'normal';
UPDATE setting SET default_value = '"cpu"' WHERE key = 'ui.renderer' AND default_value = 'cpu';
UPDATE setting SET value = '"' || value || '"'
WHERE key IN ('ui.startup_window', 'ui.renderer') AND value NOT LIKE '"%' AND value <> '';
