# dirstat

dirstat is an open-source disk usage analyzer for Windows in the style of WinDirStat: pick a drive or folder, see which folders and file types use the space, and act on items through Explorer's own context menu. It is written in Rust with an egui interface.

The scan is the point of the project. On an NTFS drive it reads the Master File Table directly instead of walking every directory, both for the whole drive and for a folder on it. Other filesystems and network paths (`\\server\share`) use a parallel directory walk, as does any scan whose MFT cannot be read (for example without administrator rights).

## Build and run

dirstat is not distributed as a prebuilt executable; build it from source.

1. Install Rust with [rustup](https://rustup.rs) (the default `x86_64-pc-windows-msvc` toolchain). Its installer offers the Visual Studio C++ Build Tools if they are missing; install them, as the MSVC linker is required.
2. Clone and build:

   ```
   git clone https://github.com/duccsuccer/dirstat.git
   cd dirstat
   cargo build --release
   ```

3. Run `target\release\dirstat.exe`, or `cargo run --release`.

The executable asks for administrator rights when it starts (its manifest requires them). The MFT scan needs them; the app does not relaunch itself.

### Signing (optional)

An unsigned build runs, but Windows shows its UAC prompt with "Unknown publisher". To sign your build with a self-signed certificate (this marks the file as yours; Windows still does not trust it, so the prompt keeps that wording unless you also trust the certificate):

1. Install the Windows SDK's signing tools (`signtool.exe`), for example from the Visual Studio Installer ("Windows 11 SDK").
2. Create a code-signing certificate in your user store, once, in PowerShell, and note its thumbprint:

   ```
   New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=dirstat" -CertStoreLocation Cert:\CurrentUser\My -KeyUsage DigitalSignature -NotAfter (Get-Date).AddYears(3)
   ```

3. Sign after every release build, as a rebuild replaces the signed file:

   ```
   & "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\signtool.exe" sign /sha1 <thumbprint> /s My /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 target\release\dirstat.exe
   ```

   Adjust the SDK version folder to the one installed. `Get-AuthenticodeSignature target\release\dirstat.exe` shows the signature; a self-signed one reports an untrusted root, which is expected.

For a signature other PCs trust, use a certificate from a commercial certificate authority or Azure Trusted Signing with the same `signtool` command.

## The window

Minimal, with square corners and one pink accent. Colours come from five pastels: Alabaster Grey #d8e2dc (separators), Powder Petal #ffe5d9 (header rows), Pastel Pink #ffcad4 (selection), Cherry Blossom #f4acb7 (accent) and Dusty Mauve #9d8189 (secondary text); the treemap swatches start from the same five. Light and dark follow the Windows app mode (Settings > Personalization > Colors, "Choose your app mode"): the window is read at startup, and again when the window regains focus or the system theme changes, so a switch shows after you return to dirstat. The shell menu follows the same setting. The panes are separated by 1px lines in the theme's separator colour; the status line is a thin bar at the bottom.

- Top bar: a Select dropdown listing each drive as "[C:] Local Disk" (the name Explorer gives it) and, last, <Select Folder...>; it starts on C:. The filled Scan button scans what it shows, and the text link Rescan repeats the last scan. Below them, the scan status (live file and byte counters while scanning, then how long the scan took and which scanner ran) and a thin progress line as wide as the buttons (measured against the drive's used space for a whole-drive scan, animated for a folder). On the right of a vertical divider, muted labels with their values: Selection path, Total space, Space used and Space free, the last two with their share of the total.
- Folder tree (left): Folder, Share (a thin bar of the item's share of its parent), Size (logical), Allocated (size on disk) and Files, then Items and Folders when the pane is wide enough. A narrow pane drops the columns at the right first; the Folder column keeps at least 200 points. Folders have a chevron (down when open, right when closed); click it to expand or collapse. Rows are ordered by Allocated; the columns cannot be re-sorted. There is no Modified column: the scan does not read timestamps.
- File types (right, 420 points wide by default, at least 240; drag its left edge to resize): one row per extension with its treemap colour, the extension, the name Windows gives the type, its size on disk, its percentage of the total and its file count. A narrower pane drops columns from the right (Files first), keeping the extension and type.
- Treemap (bottom, about 38% of the height between the top bar and the status line; drag its top edge to resize): a thin strip above it names the folder it shows, which is the scan root until you zoom in; one flat block per file, laid out on whole screen pixels with a 2px gap between neighbours. Large folders get a strip at the top with their name and size (cut short with "…" when it does not fit). Items under 2 pixels wide or high are not drawn: their area shows as the grey background of their folder, and clicking there selects that folder. The selection is outlined in the text colour. A status line below gives the selection's file count, Size and Allocated (of the shown folder when the selection lies outside it). Zooming resets on a rescan.
- Right-click an item in the tree or the treemap for its menu. dirstat's own items come first: Explore Folder (Explorer opens the item's folder, or the file's folder with the file selected), Command Prompt Here (a new console window in that folder), Copy Path, Export to .CSV file... (the item and everything below it, one row per folder and file, as UTF-8 with a byte order mark), Copy file and size info to clipboard (one tab-separated line), and Zoom in Treemap / Zoom out Treemap (the treemap shows the item's folder, or steps back to the parent; the tree selection stays). Below a separator come Explorer's own items (Open, Cut, Copy, Delete, Send to, Properties and so on); hold Shift while right-clicking for the extended menu (for example "Copy as path"). The scan root gets only dirstat's items. The menu follows the Windows app theme (Settings > Personalization > Colors, "Choose your app mode"): dark when apps are dark, light otherwise, read again each time it opens. Dark menus use an undocumented uxtheme call (Windows 10 1903 and later); where it is missing the menu stays light. Ctrl+C copies the selected item's path.

## Tests

```
cargo test
```

Two MFT tests are `#[ignore]`d because they read a real volume. Run them from an elevated terminal:

```
cargo test --release scan::mft -- --ignored --test-threads=1
```

## Benchmark

```
cargo run --release --example scan_bench -- C
cargo run --release --example scan_bench -- C:\some\folder
cargo run --release --example scan_bench -- --walk D:
```

To compare the two scan modes file by file on one folder (elevated), run `cargo run --release --example size_diff -- C:\some\folder`.

The benchmark prints the scan mode, elapsed seconds, file count and size on disk. `--walk` forces the directory walk. Run it from an elevated terminal to use the MFT path; unelevated, an NTFS volume falls back to the walk and the output says so.

### Results

| Mode | Target | Files | Size on disk | Seconds |
|------|--------|-------|--------------|---------|
| Mft | `C:` | not yet measured (needs an elevated run) | not yet measured (needs an elevated run) | not yet measured (needs an elevated run) |
| Mft | `C:\Users\Admin\Documents` | not yet measured (needs an elevated run) | not yet measured (needs an elevated run) | not yet measured (needs an elevated run) |
| Walk | `C:\Users\Admin\Documents` | 156,081 | 40.6 GB | 1.85 to 1.88 (warm); 6.01 on the first, cold run |
| Walk | `D:` | 59,262 | 826.2 GB | 0.47 to 0.56 |

Walk rows were measured unelevated on one machine, with the file-cache state noted above. No WinDirStat or WizTree numbers are recorded yet.

## Status and known limits

- Scan, tree, file-type and treemap views, and Explorer's context menu on any item. Other stage 2 features are not built.
- Deleting: dirstat has no delete of its own. Use Delete in the context menu (to the Recycle Bin) or hold Shift while choosing Delete (permanent); Windows asks for confirmation and handles items too large for the bin as Explorer does. When a menu command returns and the item is gone from disk, dirstat removes it from the tree and takes its size off every total. Changes that happen later, such as a Cut that is pasted elsewhere afterwards, show only after a rescan.
- The scan root (often a whole drive) has no Explorer items in its menu, and the `<metadata and unaccounted>` item has no menu at all. Rename is not offered in Explorer's items (it needs an Explorer view to edit the name in).
- A whole-drive scan adds one item at the root, `<metadata and unaccounted>`: the drive's used space (as Explorer reports it) less what the scanned files take. It holds what no file in the tree accounts for: NTFS metadata (`$MFT`, `$LogFile`, the change journal and the rest of `$Extend`, `$Bitmap`, `$Secure`), folder indexes, records the MFT scan cannot place in the tree and, in walk mode, everything the walk could not read. It cannot be opened or deleted. Folder scans and network drives have no such item.
- Size on disk counts every data stream of a file in MFT mode (alternate data streams, and the hidden stream where a WOF-compressed file keeps its data). The walk sees only what Windows reports for the main stream, which includes WOF data but not other alternate streams. A small file kept inside its MFT record counts 0 bytes on disk in both modes, as in Explorer.
- Windows and NTFS only for the fast path. Other filesystems (FAT32, exFAT, network shares) use the slower walk.
- Items the walk cannot read (no permission, locked) are left out of the totals; the top bar says how many.
- The walk recurses once per folder level, so an extremely deep folder chain could exhaust a thread stack. The MFT scan has no such limit.
- The MFT scan reads the volume as it is on disk without flushing it first, so changes made seconds before a scan may not show.
- Hard links are counted once. In an MFT folder scan a file is placed under its first link inside the folder.
- The MFT scan has **not yet been verified on a real volume**, and the window and the context menu have not been checked by eye after the latest layout change.
- Large, heavily fragmented files whose data lives in `$ATTRIBUTE_LIST` extension records: the MFT scan takes their sizes from the `$DATA` extent that starts at VCN 0 (the only one that records the stream sizes), wherever it lives, and takes a missing `$FILE_NAME` from an extension record. Only the first name found in extension records is used (further hard links held there are ignored), and a `$REPARSE_POINT` held only in an extension record is not seen.
- WOF-compressed files (`compact /exe`, used by Windows for system files) count their compressed data in both modes; the elevated test compares the two.
- There is no scan-time tree preview: the tree and treemap appear when the scan ends.
