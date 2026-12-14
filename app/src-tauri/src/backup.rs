//! Settings → iCloud → Your data (docs/icloud.md, Export and import):
//! everything Yoru knows into one `.zip`, and such a file merged into this
//! Mac. The work is `yoru_core::assistant::backup`; here are the Finder
//! dialogs, the zip (macOS's own `ditto`) and telling the pages.

use std::path::{Path, PathBuf};
use std::process::Command;

use tauri::{AppHandle, Emitter, Manager};
use yoru_core::assistant::backup;

use crate::AppState;

/// Export everything to a `.zip` the user places: its path, or `None` when
/// they cancel.
#[tauri::command]
pub async fn data_export(app: AppHandle) -> Result<Option<String>, String> {
    let Some(to) = run(|| pick_save("Yoru data.zip")).await? else { return Ok(None) };
    run(move || {
        let state = app.state::<AppState>();
        let staging = scratch("export")?;
        let result = backup::export(&state.assistant, &staging).and_then(|_| zip(&staging, &to));
        let _ = std::fs::remove_dir_all(&staging);
        result?;
        log(&format!("exported to {}", to.display()));
        Ok(Some(to.to_string_lossy().into_owned()))
    })
    .await
}

/// Merge an export the user picks into this Mac: what it added, or `None`
/// when they cancel.
#[tauri::command]
pub async fn data_import(app: AppHandle) -> Result<Option<backup::Imported>, String> {
    let Some(from) = run(pick_zip).await? else { return Ok(None) };
    run(move || {
        let state = app.state::<AppState>();
        let staging = scratch("import")?;
        let result = unzip(&from, &staging).and_then(|_| {
            let root = root_of(&staging);
            #[cfg(target_os = "macos")]
            let stores = crate::icloud::stores();
            #[cfg(not(target_os = "macos"))]
            let stores = None;
            let stores = stores.unwrap_or_else(|| yoru_core::assistant::synced::stores(&state.assistant, Some(state.watchers.clone())));
            backup::import(&state.assistant, &stores, &root)
        });
        let _ = std::fs::remove_dir_all(&staging);
        let done = result?;
        log(&format!("imported {}: {:?}, {} kept, {} notes", from.display(), done.added, done.kept, done.notes));
        tell_pages(&app, &state);
        Ok(Some(done))
    })
    .await
}

async fn run<T: Send + 'static>(job: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(job).await.map_err(|e| e.to_string())?
}

/// A fresh folder for the files on their way.
fn scratch(what: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("yoru-{what}-{}-{}", std::process::id(), yoru_core::sync::now_ms()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// The export inside the unzipped folder: at its top, or one folder down
/// when the zip was made of the folder itself.
fn root_of(dir: &Path) -> PathBuf {
    if dir.join(backup::MANIFEST).is_file() {
        return dir.to_path_buf();
    }
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join(backup::MANIFEST).is_file())
        .unwrap_or_else(|| dir.to_path_buf())
}

fn zip(dir: &Path, to: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(to);
    let status = if cfg!(target_os = "macos") {
        Command::new("ditto").args(["-c", "-k", "--norsrc"]).arg(dir).arg(to).status()
    } else {
        Command::new("zip").current_dir(dir).arg("-qr").arg(to).arg(".").status()
    };
    match status {
        Ok(s) if s.success() => Ok(()),
        _ => Err("couldn't make the zip".into()),
    }
}

fn unzip(file: &Path, to: &Path) -> Result<(), String> {
    let status = if cfg!(target_os = "macos") {
        Command::new("ditto").args(["-x", "-k"]).arg(file).arg(to).status()
    } else {
        Command::new("unzip").arg("-q").arg(file).arg("-d").arg(to).status()
    };
    match status {
        Ok(s) if s.success() => Ok(()),
        _ => Err("couldn't open the zip".into()),
    }
}

/// Finder's save dialog, through AppleScript; `None` when cancelled.
fn pick_save(name: &str) -> Result<Option<PathBuf>, String> {
    let script = format!(r#"POSIX path of (choose file name with prompt "Export Yoru's data" default name "{}")"#, name.replace('"', ""));
    let path = osascript(&script)?;
    Ok(path.map(|p| if p.extension().is_some_and(|x| x == "zip") { p } else { p.with_extension("zip") }))
}

/// Finder's open dialog for a zip; `None` when cancelled.
fn pick_zip() -> Result<Option<PathBuf>, String> {
    osascript(r#"POSIX path of (choose file with prompt "Import Yoru's data" of type {"public.zip-archive"})"#)
}

fn osascript(script: &str) -> Result<Option<PathBuf>, String> {
    if !cfg!(target_os = "macos") {
        return Err("only on macOS".into());
    }
    let out = Command::new("osascript").args(["-e", script]).output().map_err(|e| e.to_string())?;
    // Cancel exits with an error (-128).
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((out.status.success() && !path.is_empty()).then(|| PathBuf::from(path)))
}

/// Every page that shows imported data reads it again.
fn tell_pages(app: &AppHandle, state: &AppState) {
    let _ = app.emit("inbox", state.assistant.inbox.list());
    let _ = app.emit("assistant", crate::assistant::info_of(&state.assistant));
    let _ = app.emit("conversations", state.assistant.conversations());
    let _ = app.emit("tasks", state.assistant.tasks.list());
    let kinds = ["chat", "meeting", "clip", "task", "timer", "notification", "folder", "watcher", "skill", "connector", "setting", "fact"];
    let _ = app.emit("synced", kinds);
}

fn log(line: &str) {
    yoru_core::hostlog::line("data", line);
}
