/* ui.renderer: how the window is drawn, read once at start.

   cpu   Skia's software rasteriser (SLINT_BACKEND=winit-skia-software), as
         every version before 0.4.8 drew. The default.
   gpu   Skia on the GPU (SLINT_BACKEND=winit-skia), preferring the low-power
         adapter, and falling back to the software rasteriser by itself when
         no GPU surface comes up.

   `--renderer cpu|gpu` overrides it for one run, and SLINT_BACKEND overrides
   both. */

INSERT INTO setting (key, value, default_value)
SELECT 'ui.renderer', NULL, 'cpu'
WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'ui.renderer');
