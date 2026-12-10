# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project aims to follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed
- The left column keeps its width while a scan runs. Nested folders and long names used to push that column wider, and the wider size stayed after the scan
- Copies keep the source file's modified time and permissions. On macOS they also keep Finder tags, ACLs and other extended attributes, and a same-volume APFS copy is an instant clone again. The byte-progress copy added in 0.1.1 had dropped all of these
- Stop now ends a large file between buffers instead of after the whole file. The partly written temp file is removed, and a stop is not reported as a failed copy

### Added
- The selected file or folder is ringed (white, with a dark inner line) and lit on the treemap, so a pick made in the directory tree shows on the map
- The directory tree opens the folders above a selection made elsewhere (map click, keyboard) and scrolls its row into view. The selected row is filled even when the tree has no keyboard focus

## [0.1.1] - 2026-12-02

### Added
- Transfer progress under the title bar while a copy is running: a thin bar for the current file, a second thin bar for the whole queue (the running plan plus anything still waiting), and one line with speed, time remaining and percent for the file and the queue. The strip hides when nothing is copying
- Source pane treemap: **Select parent directory** in the right-click menu; **Copy To Target** in the pane header and context menu copies the selected file or folder to the target. Target pane: **Copy To Source** for the reverse direction. Copies use the same safe one-way rules as full sync (no delete, no overwrite of differing files). Selection copies can be queued while another copy runs; stop clears the queue
- Treemap tiles brighten slightly under the pointer so hover is visible alongside counterpart-pane highlights

### Fixed
- The left column keeps its width while a scan lists long file names. Directory tree rows and the live scan list ellipsize inside the column, and the full line stays on hover

## [0.1.0] - 2026-11-14

### Added
- Omarchy theme: window chrome follows `~/.local/state/omarchy/current/theme/colors.toml` (background, foreground, selection, muted, accent, and status colors) and reloads when the theme changes. On Hyprland, button, field, menu and focus corners follow `decoration:rounding`. Treemap file colors stay the per-extension palette
- Arch package files in `pkgbuild/` (desktop entry, hicolor icon, license, `/usr/bin/rsyncstat`) and packaging notes in `docs/packaging.md`. The Wayland app id is `rsyncstat`
- Named include/exclude packs (git, node, vite, rust, python) from a chevron menu, stored in `~/.config/rsyncstat/include-exclude.yaml` (or `%APPDATA%\rsyncstat\` on Windows). An existing portable file beside the binary is still used
- Parallel scanner with gitignore-style exclude presets and hatched excluded tiles
- Squarified treemap, directory tree and file-type legend
- Two-pane layout with per-pane folder controls
- Keyboard navigation, Alt mnemonics, shortcut cheat sheet and file menu
- Dithered file map on a shared pixel grid
- Community files, issue and PR templates, Dependabot
- `scripts/bundle-macos.sh` builds, signs (hardened runtime) and optionally notarizes the macOS app and a drag-to-Applications DMG
- Windows exe icon (build script), macOS `.app` bundling metadata for cargo-bundle, and a tag-triggered release workflow
- App icon, plus `scripts/make-icons.sh` to build PNG, ICO and ICNS files from one master PNG

### Changed
- Source, Target and Run sync share one evenly spaced row; Tab order now runs row by row across the window (Run sync → Source… → Target… before the filters)
- Source and Target tabs are framed toggles that match the other buttons in light and dark mode
- The first row of buttons starts at the same height in the left panel and both panes
- Sync logic moved out of the app into `rsyncstat-plan` and `rsyncstat-exec`
- App split into `app/` and `ui/` modules
- Byte formatting shared through `rsyncstat-model`

### Removed
- Unused stub crates (index, reconcile, transport, agent) and unused workspace dependencies
- Unused `PresetGroup`, `NodeId`, `should_prune_dir` and placeholder rule levels

### Fixed
- Directory tree rows were double spaced (the 30 px control height plus the focus gap); each row is now one line of text
- The left panel's edge line ran down through the status bar when the file types section had no room left
- Folder and include/exclude field text sat on the left stroke because custom frames dropped TextEdit padding
- A symlinked directory on the target could redirect a copy outside the target root
- Folder dialog on Linux runs off the UI thread so the window stays responsive while the portal is open
