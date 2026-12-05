# dirstat

Fast Windows disk space analyzer written in Rust and `egui`/`eframe`.

- **Scanning**: Direct NTFS `$MFT` reader (requires elevation) with automatic iterative Win32 directory-walk fallback.
- **Views**: Folder tree with live filtering and multi-selection, file-type legend, and shaded squarified treemap with zoom.
- **Explorer integration**: Native shell context menu, Recycle Bin / permanent delete, inline rename, clipboard actions, and Windows File Explorer keyboard shortcuts.

## Build & Verify

```powershell
cargo build --release
cargo clippy --all-targets -- -D warnings
cargo test --lib
```
