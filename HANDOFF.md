# dirstat: handoff

Project: dirstat, WinDirStat-style disk usage analyzer for Windows (Rust, egui).
Folder: C:\Users\Admin\Documents\dirstat. Branch: `stage1` (upstream `origin/main`).

## Goal
Restyle the UI with the user's five-colour palette: Alabaster Grey #d8e2dc, Powder Petal #ffe5d9,
Pastel Pink #ffcad4, Cherry Blossom #f4acb7, Dusty Mauve #9d8189.

## Done (uncommitted)
- src/theme.rs: LIGHT and DARK palettes rebuilt from the five colours (accent Cherry Blossom,
  selection Pastel Pink / dark mauve, header rows Powder Petal, separators Alabaster Grey,
  muted text Dusty Mauve, treemap swatches start from the five). Dark `neutral` darkened to
  #3b3035 so Dusty Mauve blocks stay visible. Text selection stroke uses `on_accent`.
  Tests updated for the new background values.
- README.md: one sentence naming the five colours and their roles.
- Checked: `cargo test` 145 passed, `cargo clippy --all-targets` clean; dark mode checked by
  launching the app, scanning C: and taking screenshots.

## Not done
- Light mode not checked in the running app (it follows the Windows app mode; not switched).
- Not committed (user did not ask yet).

## Git (as of last check)
- Modified: README.md, src/theme.rs. Untracked: HANDOFF.md, *.png screenshots in the root.
- `stage1` had 0 commits ahead of `origin/main` (no fetch done). No PR checked.
- Earlier fix-wave items C2, C3, I2, I4 appear in history (c5edc00, 2c3eb48, a85befe, 63eb7fb).
  I1, I3, I5, I6 not confirmed; see the ledger.

## Next steps
1. needs user: review the colours, then `git add README.md src/theme.rs` and commit
   (e.g. `feat(theme): palette from Alabaster Grey, Powder Petal, Pastel Pink, Cherry Blossom, Dusty Mauve`).
2. needs user: switch Windows to light app mode and look at dirstat; report any low-contrast spot.
3. needs user: close the elevated dirstat windows left open by the last session (they lock
   `target\debug\dirstat.exe`, so `cargo build` fails until closed).
4. Check the ledger for remaining review findings (I1, I3, I5, I6) and the human-verify lists.

## To resume
- cargo may not be on PATH in agent shells: `$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"`.
- `cargo test`, `cargo clippy --all-targets -- -D warnings`.
- The exe requires admin (manifest). Agent shells cannot kill it; build to a scratch
  `--target-dir` if `target\debug` is locked.
- Needs the user's OK: commits, pushes, anything elevated, installs, anything outside this folder.

## Do not redo
- All colours live in src/theme.rs (`Palette`, `LIGHT`, `DARK`); UI files only read them.
- `cargo test` does not rebuild the app exe; run `cargo build` before screenshots.
- Swatches must stay 7 distinct colours and differ from `neutral` (test enforces it); accent is
  shared by both modes (test enforces it).

## Pointers
- Spec: docs/superpowers/specs/2026-10-25-dirstat-design.md
- Plan: docs/superpowers/plans/2026-10-25-dirstat-stage1.md
- Ledger: .superpowers/sdd/2026-10-25-dirstat-stage1/progress.md
