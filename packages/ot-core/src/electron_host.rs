//! Shared launcher for the `apps/electron-host/` shell.
//!
//! Both the desktop agent and the Terminal need to spawn the same
//! Electron-app shell when an app requests the Electron engine. This module
//! owns the search-and-spawn logic so both call sites stay aligned.
//!
//! Resolution order:
//!
//! - **Shell folder** (`main.js` + `package.json`):
//!   1. `OT_ELECTRON_HOST_OVERRIDE` env var — point at `apps/electron-host/`
//!      during development.
//!   2. `<exe-dir>/electron-host/` — the ship-alongside layout used in
//!      release builds.
//!
//! - **Electron binary**:
//!   1. `OT_ELECTRON_BIN` env var — explicit override.
//!   2. The catalog-installed runtime at
//!      `<cache-root>/electron/<version>/`.
//!   3. The nearest `node_modules/electron/dist/` from the shell folder up —
//!      populated by `npm run setup:electron-host` during development.

use std::path::{Path, PathBuf};

use crate::engine::{binding_path, EngineBinding};

/// `npm` arguments that download the Electron binary once the electron-host
/// package is installed. Since Electron 42 the `electron` npm package no
/// longer does this in `postinstall`, so `npm install` alone leaves
/// `electron/dist/` empty.
///
/// The workspace is named by its path, not its package name, so this line
/// is the same in every scaffolded workspace whatever its npm scope.
/// `--no` stops npm fetching an `install-electron` package from the registry
/// if the local bin is missing (electron older than 42).
const DOWNLOAD_ELECTRON_ARGS: [&str; 6] = [
    "exec",
    "--no",
    "-w",
    "apps/electron-host",
    "--",
    "install-electron",
];

/// Resolve the directory that contains the electron-host shell entry point.
pub fn locate_electron_shell() -> Result<PathBuf, String> {
    if let Ok(raw) = std::env::var("OT_ELECTRON_HOST_OVERRIDE") {
        let p = PathBuf::from(&raw);
        if p.is_dir() && p.join("main.js").is_file() {
            return Ok(p);
        }
        tracing::warn!(
            "OT_ELECTRON_HOST_OVERRIDE={} is not a usable shell directory; falling back",
            p.display()
        );
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "exe has no parent dir".to_string())?;
    let candidate = dir.join("electron-host");
    if candidate.is_dir() && candidate.join("main.js").is_file() {
        return Ok(candidate);
    }
    Err(format!(
        "electron-host shell not found — expected {} or set OT_ELECTRON_HOST_OVERRIDE to apps/electron-host",
        candidate.display(),
    ))
}

/// Resolve the Electron executable to launch the shell with.
pub fn locate_electron_binary(
    binding: &EngineBinding,
    cache_root: &Path,
    shell_dir: &Path,
) -> Result<PathBuf, String> {
    if let Ok(raw) = std::env::var("OT_ELECTRON_BIN") {
        let p = PathBuf::from(&raw);
        if p.is_file() {
            return Ok(p);
        }
        tracing::warn!(
            "OT_ELECTRON_BIN={} is not a file; falling back",
            p.display()
        );
    }

    let cache_dir = binding_path(cache_root, binding);
    if let Some(bin) = electron_binary_in(&cache_dir) {
        return Ok(bin);
    }

    if let Some(bin) = electron_binary_in_node_modules(shell_dir) {
        return Ok(bin);
    }

    Err(format!(
        "Electron binary not found — install it via the engine picker, set OT_ELECTRON_BIN, or run `npm run setup:electron-host` from the workspace root (cache: {}, shell: {})",
        cache_dir.display(),
        shell_dir.display(),
    ))
}

/// Find the Electron executable inside an unpacked runtime folder (the
/// layout produced by extracting an upstream Electron release zip, or by
/// the npm `electron` package's `dist/` directory).
pub fn electron_binary_in(dir: &Path) -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec![
            dir.join("Electron.app/Contents/MacOS/Electron"),
            dir.join("Electron"),
        ]
    } else if cfg!(target_os = "windows") {
        vec![dir.join("electron.exe")]
    } else {
        vec![dir.join("electron")]
    };
    candidates.into_iter().find(|p| p.is_file())
}

fn electron_binary_in_node_modules(shell_dir: &Path) -> Option<PathBuf> {
    // Walk up ancestor directories to find electron/dist — npm workspaces
    // hoist the package to the monorepo root, so it won't be under shell_dir.
    let mut dir = shell_dir;
    loop {
        let dist = dir.join("node_modules").join("electron").join("dist");
        if let Some(bin) = electron_binary_in(&dist) {
            return Some(bin);
        }
        {
            let parent = dir.parent()?;
            dir = parent;
        }
    }
}

/// Return `true` if both the electron-host shell and the Electron binary can
/// be located right now. Cheap (no subprocess). Used for pre-flight checks.
pub fn is_ready(binding: &EngineBinding, cache_root: &Path) -> bool {
    locate_electron_shell()
        .and_then(|shell| locate_electron_binary(binding, cache_root, &shell))
        .is_ok()
}

/// Spawn the electron-host shell pointed at `url`. The Electron binary is
/// invoked as `<bin> <shell-folder>` with `OT_URL` / `OT_TITLE` / `OT_APP_ID`
/// passed via env. Returns once the child is launched (Electron's own
/// startup is async and not awaited here — the Terminal/desktop-agent do not block on it).
///
/// If the Electron binary is missing and `OT_ELECTRON_HOST_OVERRIDE` is set
/// (dev mode), this function automatically runs
/// `npm install -w @one-terminal/electron-host` from the derived workspace
/// root before retrying. The install is blocking and may take ~30 s on the
/// first run; subsequent launches are instant (binary cached in node_modules).
pub fn spawn_electron_app(
    binding: &EngineBinding,
    cache_root: &Path,
    app_id: &str,
    url: &str,
    title: &str,
) -> Result<std::process::Child, String> {
    spawn_electron_app_with(binding, cache_root, app_id, url, title, |_, _| {})
}

/// Which command [`spawn_electron_app_with`]'s `configure` is adjusting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElectronCommand {
    /// Dev mode's `npm` commands that fetch Electron (`npm install`, then the
    /// package's `install-electron` bin). npm runs third-party install
    /// scripts: give them nothing meant for the host.
    Install,
    /// The Electron host itself.
    Host,
}

/// Returns the Electron host process, so the caller can track and kill it.
///
/// [`spawn_electron_app`], letting the caller adjust each command it runs —
/// e.g. to set trace context and strip credentials from the environment —
/// without this crate knowing about telemetry. `configure` is applied to the
/// Electron command ([`ElectronCommand::Host`]) and, in dev mode, to the
/// `npm install` that fetches it ([`ElectronCommand::Install`]).
pub fn spawn_electron_app_with(
    binding: &EngineBinding,
    cache_root: &Path,
    app_id: &str,
    url: &str,
    title: &str,
    configure: impl Fn(&mut std::process::Command, ElectronCommand),
) -> Result<std::process::Child, String> {
    let shell = locate_electron_shell()?;
    let bin = match locate_electron_binary(binding, cache_root, &shell) {
        Ok(b) => b,
        Err(e) => {
            // Auto-install only in dev mode (when the shell override is set).
            // In release builds the binary must ship alongside the app.
            if std::env::var("OT_ELECTRON_HOST_OVERRIDE").is_ok() {
                tracing::warn!("{e}");
                auto_install_binary(&shell, &configure)?;
                locate_electron_binary(binding, cache_root, &shell)?
            } else {
                return Err(e);
            }
        }
    };
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg(&shell)
        .env("OT_APP_ID", app_id)
        .env("OT_URL", url)
        .env("OT_TITLE", title);
    configure(&mut cmd, ElectronCommand::Host);
    cmd.spawn()
        .map_err(|e| format!("spawn electron {}: {e}", bin.display()))
}

/// Run `npm install -w @one-terminal/electron-host` from the workspace root
/// derived from the shell directory (`shell_dir/../../`), then download the
/// Electron binary ([`DOWNLOAD_ELECTRON_ARGS`]).
fn auto_install_binary(
    shell_dir: &Path,
    configure: &dyn Fn(&mut std::process::Command, ElectronCommand),
) -> Result<(), String> {
    let workspace_root = shell_dir
        .parent() // apps/
        .and_then(|p| p.parent()) // workspace root
        .filter(|p| p.join("package.json").exists())
        .ok_or_else(|| {
            format!(
                "cannot locate npm workspace root from {}; \
                 run `npm install -w @one-terminal/electron-host` manually",
                shell_dir.display()
            )
        })?;

    tracing::info!(
        "running `npm install -w @one-terminal/electron-host` \
         from {} …",
        workspace_root.display()
    );

    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let mut cmd = std::process::Command::new(npm);
    cmd.args(["install", "-w", "@one-terminal/electron-host"])
        .current_dir(workspace_root);
    configure(&mut cmd, ElectronCommand::Install);
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run npm: {e}"))?;

    if status.success() {
        let mut download = std::process::Command::new(npm);
        download
            .args(DOWNLOAD_ELECTRON_ARGS)
            .current_dir(workspace_root);
        configure(&mut download, ElectronCommand::Install);
        let downloaded = download
            .status()
            .map_err(|e| format!("failed to run npm: {e}"))?;
        if !downloaded.success() {
            return Err(format!(
                "downloading the Electron binary failed; \
                 run `npm run setup:electron-host` manually from {}",
                workspace_root.display()
            ));
        }
        tracing::info!("install complete — Electron binary ready");
        Ok(())
    } else {
        Err(format!(
            "npm install -w @one-terminal/electron-host failed; \
             run it manually from {}",
            workspace_root.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_args_run_the_electron_packages_install_bin() {
        // Electron 42+ only fetches its binary through this bin, not postinstall.
        assert_eq!(
            DOWNLOAD_ELECTRON_ARGS,
            [
                "exec",
                "--no",
                "-w",
                "apps/electron-host",
                "--",
                "install-electron"
            ]
        );
    }
}
