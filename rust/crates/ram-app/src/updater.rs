//! The update helper process (`--apply-update`) and starting it from the app.
//! Port of UpdateInstaller.StartHelperAsync / RunHelperAsync / Restart.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use ram_core::update::{self, EXE_NAME};
use ram_core::{Error, Result};

use crate::platform;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hidden(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Copies the running EXE into the work folder and starts it as the update helper. Waits until the
/// helper has verified the payload (`ready`) so the app only closes when the update can proceed.
pub async fn start_helper(root: PathBuf, work: PathBuf, data_root: PathBuf) -> Result<Child> {
    let executable = std::env::current_exe().map_err(|_| Error::user("Cannot find the running executable."))?;
    if !same_path(&std::path::absolute(&executable)?, &std::path::absolute(&root)?.join(EXE_NAME)) {
        return Err(Error::user("Install updates from the extracted portable release, not a development build."));
    }
    let helper = work.join("Updater.exe");
    if helper.exists() {
        return Err(Error::user("The update folder is not empty."));
    }
    std::fs::copy(&executable, &helper)?;
    let pid = std::process::id();
    let ticks = platform::start_ticks(pid).ok_or_else(|| Error::user("Windows could not identify this app for the updater."))?;
    let mut child = hidden(Command::new(&helper).args([
        "--apply-update".as_ref(),
        root.as_os_str(),
        work.as_os_str(),
        pid.to_string().as_ref(),
        ticks.to_string().as_ref(),
        data_root.as_os_str(),
    ]))
    .spawn()
    .map_err(|_| Error::user("Windows could not start the updater."))?;
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        let exited = !matches!(child.try_wait(), Ok(None));
        if work.join("failure.txt").exists() || exited {
            let _ = child.kill();
            return Err(Error::user("The updater could not prepare the release. The current app is still running."));
        }
        if work.join("ready").exists() {
            return Ok(child);
        }
        crate::rt::sleep(Duration::from_millis(150)).await;
    }
    let _ = child.kill();
    Err(Error::user("The updater did not become ready in time. Try again."))
}

fn read_small(path: &Path, max: u64) -> Result<Vec<u8>> {
    if std::fs::metadata(path)?.len() > max {
        return Err(Error::user("Update information is too large."));
    }
    Ok(std::fs::read(path)?)
}

fn restart(root: &Path, data_root: &Path, work: &Path) {
    let mut command = Command::new(root.join(EXE_NAME));
    command.current_dir(root).arg("--data-dir").arg(data_root);
    let token = work.join("unlock-once.dpapi");
    if token.exists() {
        command.arg("--unlock-token").arg(token);
    }
    let _ = command.spawn();
}

/// Entry point for `RobloxAccountManager.exe --apply-update root work pid startTicks dataRoot`.
pub fn run_helper(args: &[String]) -> i32 {
    let mut valid_work = false;
    let mut parent_exited = false;
    let (mut root, mut work, mut data_root) = (PathBuf::new(), PathBuf::new(), PathBuf::new());
    let result = (|| -> Result<()> {
        if args.len() != 6 {
            return Err(Error::user("Invalid update arguments."));
        }
        root = std::path::absolute(args[1].trim_end_matches(['\\', '/']))?;
        work = std::path::absolute(&args[2])?;
        data_root = std::path::absolute(&args[5])?;
        let helper = std::env::current_exe().map_err(|_| Error::user("Cannot identify the updater executable."))?;
        if !update::is_work_folder(&root, &work) || !same_path(&helper, &work.join("Updater.exe")) {
            return Err(Error::user("Invalid updater location."));
        }
        update::no_links(&root, &work)?;
        valid_work = true;
        if update::digest_file(&root.join(EXE_NAME))? != update::digest_file(&helper)? {
            return Err(Error::user("The original application changed before updating."));
        }
        let bytes = read_small(&work.join("manifest.json"), 4096)?;
        let signature = read_small(&work.join("manifest.sig"), 64)?;
        let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| Error::user("The update manifest is invalid."))?;
        let version = json.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let signed = update::verify(&bytes, &signature, &version, None)?;
        if update::parse_version(&version)? < update::parse_version(update::current_version())? {
            return Err(Error::user("An older release cannot replace this version."));
        }
        let payload = work.join("payload");
        let hashes = update::extract_verified(&work.join("release.zip"), &payload, &signed, None)?;
        let pid: u32 = args[3].parse().map_err(|_| Error::user("Invalid update arguments."))?;
        let ticks: i64 = args[4].parse().map_err(|_| Error::user("Invalid update arguments."))?;
        let alive = platform::start_ticks(pid);
        if let Some(started) = alive {
            let image = platform::process_image(pid);
            if started != ticks || !image.is_some_and(|i| same_path(&i, &root.join(EXE_NAME))) {
                return Err(Error::user("The original application identity changed."));
            }
        }
        std::fs::write(work.join("ready"), "ready")?;
        if alive.is_some() && !platform::wait_exit(pid, Duration::from_secs(60)) {
            return Err(Error::user("The original application did not close in time. No files were installed."));
        }
        parent_exited = true;
        let parent = root.join(".updates");
        let _lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(parent.join("install.lock"))?;
        update::apply_payload(&payload, &root, &work.join("backup"), &hashes)?;
        drop(_lock);
        std::fs::write(work.join("completed"), "completed")?;
        let _ = std::fs::remove_file(parent.join("last-error.txt"));
        restart(&root, &data_root, &work);
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            if valid_work {
                let reason = match &error {
                    Error::User(m) => m.clone(),
                    _ => "The update could not read or replace its application files. Check folder permissions and available disk space.".into(),
                };
                let _ = std::fs::write(work.join("failure.txt"), reason);
                if parent_exited {
                    let _ = std::fs::write(root.join(".updates").join("last-error.txt"), "Update failed; check the backup in .updates if recovery is needed.");
                    restart(&root, &data_root, &work);
                }
            }
            1
        }
    }
}
