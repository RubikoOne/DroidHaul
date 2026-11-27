//! Installing and updating through Velopack.
//!
//! An installed copy checks GitHub Releases once at startup and downloads a newer version
//! in the background. The window then offers a restart; otherwise the update is applied
//! quietly when the app closes. A copy run straight from `target\` (not installed) never
//! checks.

use std::sync::{Arc, Mutex};

use eframe::egui;
use velopack::sources::{FileSource, GithubSource};
use velopack::{UpdateCheck, UpdateInfo, UpdateManager, VelopackApp};

/// Where releases are published.
pub const REPO: &str = "https://github.com/RubikoOne/DroidCopy";

/// Velopack's install, update and uninstall hooks. Must run first thing in `main`: when
/// the installer or updater launches the app with one of its hook arguments, this handles
/// it and exits.
pub fn handle_installer_hooks() {
    VelopackApp::build().run();
}

#[derive(Clone, Default)]
pub struct Updater {
    ready: Arc<Mutex<Option<(UpdateManager, UpdateInfo)>>>,
}

impl Updater {
    /// Check for and download an update on a background thread.
    pub fn spawn_check(&self, ctx: egui::Context) {
        let ready = self.ready.clone();
        std::thread::spawn(move || {
            // Testing aid: DROIDCOPY_UPDATE_DIR=<folder> reads releases from a local `vpk pack`
            // output folder instead of GitHub.
            let made = match std::env::var_os("DROIDCOPY_UPDATE_DIR") {
                Some(dir) => UpdateManager::new(FileSource::new(dir), None, None),
                None => UpdateManager::new(GithubSource::new(REPO, None, false), None, None),
            };
            let um = match made {
                Ok(um) => um,
                Err(e) => {
                    crate::dlog!("updates: not installed, not checking ({e})");
                    return;
                }
            };
            let info = match um.check_for_updates() {
                Ok(UpdateCheck::UpdateAvailable(info)) => *info,
                Ok(_) => return,
                Err(e) => {
                    crate::dlog!("updates: check failed: {e}");
                    return;
                }
            };
            if let Err(e) = um.download_updates(&info, None) {
                crate::dlog!("updates: download failed: {e}");
                return;
            }
            *ready.lock().unwrap() = Some((um, info));
            ctx.request_repaint();
        });
    }

    /// The version that is downloaded and ready to install.
    pub fn ready_version(&self) -> Option<String> {
        self.ready.lock().unwrap().as_ref().map(|(_, info)| info.TargetFullRelease.Version.clone())
    }

    /// Install the downloaded update and start the new version. Exits this process.
    pub fn restart_now(&self) {
        if let Some((um, info)) = self.ready.lock().unwrap().take()
            && let Err(e) = um.apply_updates_and_restart(&info)
        {
            crate::dlog!("updates: could not restart into the update: {e}");
        }
    }

    /// Have the updater install the downloaded update, without any UI, once this process
    /// has exited.
    pub fn apply_on_exit(&self) {
        if let Some((um, info)) = self.ready.lock().unwrap().take()
            && let Err(e) = um.wait_exit_then_apply_updates(&info, true, false, Vec::<String>::new())
        {
            crate::dlog!("updates: could not schedule the update: {e}");
        }
    }
}
