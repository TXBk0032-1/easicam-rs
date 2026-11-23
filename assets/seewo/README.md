# Seewo 4419 toolbar vectors

Source: the EasiCamera 2.1.0.4419 installation under `seewofast/EasiCameraSetup_extracted/EasiCamera_2.1.0.4419/Main`. Original assemblies were read as managed resources; the camera application was not launched. User authorized reuse of these assets.

`source-assemblies.json` records exact SHA-256 and assembly version. `manifest.json` maps each Rust icon and SVG to the original assembly, BAML resource and resource key. The core camera-specific shapes come from EasiCamera.exe `resources/image/easicameraimages.baml`; Menu, Eraser, Help, Add and Up come from the bundled Cvte.EasiUI.dll `images/image.displaytoolbar.baml`.

Original WPF resource dictionaries (including exact cubic paths), extraction scripts, and visual comparison are in `work/ui-reference`. `export-icons.ps1` creates these SVGs and `src/seewo_icons.rs` from the original WPF Geometry using `GetFlattenedPathGeometry(0.015, Absolute)`. The original 32x32 grid is retained. All selected geometries use EvenOdd fill. ChevronDown is the original Geometry.Up reflected vertically about y=16.

Rendering uses Canvas::fill_path and the caller's selected/normal/disabled color; source icons are filled silhouettes, so the old stroke-width setting does not thicken them. Custom icon callbacks retain the existing interface.

Visual verification: `work/ui-reference/icons-original-vs-contours.png` renders each original WPF geometry alongside the generated SVG contours at 64px. The 18 pairs were visually inspected and matched, including holes in the camera, eraser and gear.

Sidebar extension: Compare, Save, Collapse, Import and EmptyAlbumArrow are also extracted from EasiCamera.exe. Import keeps its original 16x16 grid. EmptyAlbumArrow comes from Image.SlideBar.NoSlideArrow; its two original rounded 2-unit pens are widened using WPF, then the DrawingImage bounds are normalized. The rectangular natural aspect ratio is retained by the Rust renderer. The contact sheet now covers all 23 symbols.

自动扫描: ImageEnhance comes from EasiCamera.exe `Geometry.ImageEnhance` (the toolbar's 自动扫描 button), flattened the same way at tolerance 0.015 in its 32x32 grid.
