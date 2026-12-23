/* New in 0.4.10 (issue #50).

   ui.state_color.progress    the progress bars' colour: #rrggbb, or empty
                              for the built-in blue.
   ui.state_color.selection   a selected row's background: #rrggbb, or empty
                              for the desktop's selection colour.
   ui.selected_text_outline   outline the text on a selected row, and
   ui.selected_text_shadow    draw a shadow under it - either keeps the
                              state colours readable on the selection, which
                              they otherwise give way to. Both off. */

INSERT INTO setting (key, value, default_value)
SELECT k, NULL, d FROM (
    SELECT 'ui.state_color.progress' AS k, '' AS d UNION ALL
    SELECT 'ui.state_color.selection', '' UNION ALL
    SELECT 'ui.selected_text_outline', 'false' UNION ALL
    SELECT 'ui.selected_text_shadow', 'false'
)
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = k);
