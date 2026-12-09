# Supermarine

SSH and SFTP client (terminal, files, tunnels, folder mirror, Docker, monitor, RDP/VNC) for Windows, macOS, Linux and Android. Tauri 2: React 18 + TypeScript + Tailwind 3 in `src/`, Rust in `src-tauri/`.

This checkout is the redesign of the app, renamed from Submarine to Supermarine. `PLAN.md` is the tracker: phases, what is done, what is open and why. Read it before UI work and update it when a phase item changes.

## Commands

```sh
npm install
npm run dev                # frontend only, http://localhost:1420
npm run tauri dev          # the real app
npm run typecheck          # tsc --noEmit
npm run build              # typecheck + vite build
cargo test --manifest-path src-tauri/Cargo.toml
cargo check --manifest-path src-tauri/Cargo.toml
```

There is no linter and no frontend test suite. Before saying done: `npm run build`, and `cargo check` (plus `cargo test` for the modules touched) when Rust changed. Android scripts (`npm run android:*`) are PowerShell and only run on Windows.

## Git

- `origin` is the fork (`david-prochazka/Submarine`), `upstream` is the original (`sinaxhpm/submarine`). Never push to `upstream` and never open a pull request there unless asked.
- Work happens on `DP-redesign`: commit and push to `origin` directly. No Jira keys, no merge requests.
- `main` tracks upstream and uses its style (`feat(scope): … (#123)`); don't commit to it.

## Layout

- `src/DesktopApp.tsx` (about 3,500 lines) holds the app shell, routing between sections and most state. `src/components/` has one file per panel or sheet, `src/ui/` the shared dialog, confirm and focus helpers, `src/util/` per-device stores and pure helpers, `src/fs/` the local and remote file providers.
- `src-tauri/src/lib.rs` (about 22,000 lines) has the Tauri builder and nearly every `#[tauri::command]`. Search it, don't read it whole. Feature modules sit beside it (`ssh_manager.rs`, `mirror.rs`, `monitor.rs`, `probe.rs`, …). `src-tauri/macos/*.swift` is built into a static library by `build.rs`. `src-tauri/vendor/` holds patched crates: leave them alone.
- `website/` is the static marketing site with its own build (`node website/build.mjs`) and 12 languages; see `website/README.md`.
- `brand/` has the logo sources; `app-icon.png` and `src-tauri/icons/` are generated from them with `tauri icon`.

## Rules that are easy to break

- **Names that stay `submarine`.** Only the visible name changed. The identifier `com.submarine.app`, `.submarine` profile files, every `submarine-*` localStorage key and event, `submarine-data`, `.submarine-trash`, the crypto domain tags, the crate, binary and package names, env vars, the cloud host and the repo URL keep the old name so existing installs and vaults keep working. Don't rename them.
- **Colours go through tokens.** `src/App.css` defines the tokens for dark (`:root`) and light (`:root[data-theme="light"]`); `tailwind.config.js` maps `zinc`, `white`, `black` and the status hues onto them. Use the mapped classes and the surfaces (`surface`, `panel`, `elevated`, `field`, `bg-terminal`, `bg-scrim`), not hex values. Reuse the shared classes (`btn`, `btn-primary`, `btn-danger`, `btn-ghost`, `icon-btn`, `seg`, `field`, `pill`) and `FormRows` before writing new ones.
- **Design conventions.** Sentence case everywhere, no uppercase labels, no backdrop blur or glow shadows, text no smaller than 11px. Check every UI change in dark and light and at phone width (360 px).
- **Shortcuts.** ⌘ on the Mac becomes Ctrl+Shift elsewhere, because plain Ctrl belongs to the shell. App shortcuts don't fire over a dialog or on phones.
- **Dialogs.** Use `ui/modalDialog.ts` and `ui/modalTabTrap.ts`: Escape closes, Tab stays inside, focus returns to the opener. Confirms go through `ui/confirm.tsx`, not `window.confirm`.
- **Per-device state** (favourites, last connected, monitor rules, appearance) lives in localStorage by server uuid. Putting it in the profile would change the synced, encrypted format.
- **Backend first.** A UI feature may need a command that doesn't exist. Check `src-tauri` before building the UI, and list what the app can't do in `PLAN.md` instead of faking it.
- **Security surface.** The CSP in `src-tauri/tauri.conf.json` and the permissions in `src-tauri/capabilities/` are deliberately tight. Don't loosen them or add Tauri plugins without asking.
