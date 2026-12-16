# Filetype icons

`resolve` shares display-only filename/MIME glyphs between the TUI and the Slint client. It borrows metadata, has no filesystem or attachment authority, and does not choose fonts, colors, hit targets, or caption text. Those belong to the frontend.

Use the pinned `devicons` 0.6.13 catalog (Apache-2.0, about 22 KiB compressed, no build script and only `lazy_static`) for exact basenames and case-insensitive extensions, then MIME when the name is unknown. Its `File::name` lookup with the fixed `/` sentinel must not perform filesystem I/O. Recheck on upgrades. The native cards already used this resolver; both clients already bundle compatible Nerd Font coverage. The TUI card and caption regressions check the exact catalog and MIME paths. Verify fonts on both actual surfaces when changing a glyph.
