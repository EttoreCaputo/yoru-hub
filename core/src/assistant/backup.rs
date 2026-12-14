//! Export and import of everything Yoru knows (docs/icloud.md, Export and
//! import): a copy of the data folder's own data, to carry it to another
//! Mac or to another build of Yoru Hub (the development and the public
//! build sync through two separate iCloud databases).
//!
//! The import merges: it adds what this Mac doesn't have and leaves
//! everything already here as it is. It goes through the same stores as
//! iCloud sync ([`super::synced::stores`]), the export opened as if it were
//! another Mac, so every kind of data is read and written the way sync does.
//! Afterwards everything is queued for iCloud, so the other Macs get it too.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;

use super::Assistant;
use super::watchers::Watchers;
use crate::sync::{Field, Record, Store};
use crate::timers::Timers;

/// The file that marks a folder as an export.
pub const MANIFEST: &str = "yoru-export.json";
/// The files and folders of the data folder that are data. Left out:
/// secrets (`keys.json`; tokens are in the keychain), what each Mac
/// downloads or rebuilds (models, voices, `history.db`), the hardware near
/// this Mac (boards, the Pocket) and logs.
const FILES: &[&str] = &[
    "assistant.json",
    "connectors.json",
    "conversation.json",
    "conversation_title.json",
    "folders.json",
    "inbox.json",
    "tasks.json",
    "timers.json",
    "watchers.json",
];
const FOLDERS: &[&str] = &["conversations", "meetings", "spoken", "skills", "brain", "shots"];
/// Records per round when reading the export.
const BATCH: usize = 200;

/// What an import added.
#[derive(Debug, Default, Serialize)]
pub struct Imported {
    /// Records added, by kind (`fact`, `chat`, `meeting`…).
    pub added: BTreeMap<String, usize>,
    /// Records already here, left as they are.
    pub kept: usize,
    /// Notes added, and notes already here with the same name (kept).
    pub notes: usize,
    pub notes_kept: usize,
    pub shots: usize,
}

/// Write everything into `to`, an empty folder.
pub fn export(a: &Assistant, to: &Path) -> Result<(), String> {
    let dir = a.dir().ok_or("no data folder")?;
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for name in FILES {
        let file = dir.join(name);
        if file.is_file() {
            copy_file(&file, &to.join(name))?;
        }
    }
    for name in FOLDERS {
        copy_tree(&dir.join(name), &to.join(name))?;
    }
    a.memory.copy_to(&to.join("memory.db"))?;
    // This Mac's id and its ledgers: what each item's stamps are.
    let sync = dir.join("sync");
    for entry in fs::read_dir(&sync).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "device" || (name.ends_with(".json") && !name.starts_with("cloudkit")) {
            copy_file(&entry.path(), &to.join("sync").join(&name))?;
        }
    }
    let manifest = serde_json::json!({
        "format": 1,
        "made": crate::sync::now_ms(),
        "device": crate::sync::device(Some(dir)),
        "version": env!("CARGO_PKG_VERSION"),
    });
    fs::write(to.join(MANIFEST), manifest.to_string()).map_err(|e| e.to_string())
}

/// Merge the export in `from` into this Mac: `stores` are this Mac's, in the
/// order [`super::synced::stores`] gives them (the ones iCloud sync uses,
/// when it runs, so their ledgers stay one).
pub fn import(a: &Assistant, stores: &[Arc<dyn Store>], from: &Path) -> Result<Imported, String> {
    if !from.join(MANIFEST).is_file() {
        return Err("this isn't an export of Yoru Hub".into());
    }
    let other = Arc::new(Assistant::open(Some(from.to_path_buf()), Arc::new(Timers::open(Some(from.join("timers.json"))))));
    let watchers = Arc::new(Watchers::open(Some(from.join("watchers.json"))));
    let theirs = super::synced::stores(&other, Some(watchers));
    let mut done = Imported::default();
    for (src, dst) in theirs.iter().zip(stores) {
        src.requeue();
        let mut records = Vec::new();
        // Memory records are weighed together (entities before what refers
        // to them); the others a batch at a time, as some carry audio.
        let memory = src.changes(1).first().is_some_and(|r| r.zone == "Memory");
        loop {
            let batch = src.changes(BATCH);
            if batch.is_empty() {
                break;
            }
            src.sent(&batch);
            if memory {
                records.extend(batch);
            } else {
                merge(dst.as_ref(), batch, &mut done);
            }
        }
        if memory {
            let records = same_people(a, records, &mut done);
            merge(dst.as_ref(), records, &mut done);
        }
    }
    add_notes(a, from, &mut done);
    add_shots(a, from, &mut done)?;
    // What came goes to iCloud too, with everything else.
    for store in stores {
        store.requeue();
    }
    a.sync_history();
    Ok(done)
}

/// Add the records `dst` doesn't have.
fn merge(dst: &dyn Store, records: Vec<Record>, done: &mut Imported) {
    let missing = dst.missing(&records);
    done.kept += records.iter().filter(|r| !r.deleted).count() - missing.len();
    if missing.is_empty() {
        return;
    }
    dst.apply(&missing);
    for r in &missing {
        *done.added.entry(r.kind.clone()).or_default() += 1;
    }
}

/// The export's memory, made to fit this one's: a person (or place, or
/// project) with the same kind and name as one here becomes that one, and a
/// fact or relation that says what one here already says is dropped.
fn same_people(a: &Assistant, records: Vec<Record>, done: &mut Imported) -> Vec<Record> {
    let here = a.memory.entity_uids();
    let text = |r: &Record, key: &str| r.fields.get(key).and_then(Field::as_text).unwrap_or_default().to_string();
    let mut same: BTreeMap<String, String> = BTreeMap::new();
    for r in records.iter().filter(|r| r.kind == "entity") {
        if let Some(uid) = here.get(&(text(r, "kind"), text(r, "name").to_lowercase()))
            && *uid != r.uid
        {
            same.insert(r.uid.clone(), uid.clone());
        }
    }
    let said = a.memory.statements();
    let mut out = Vec::new();
    for mut r in records {
        if r.kind == "entity" && same.contains_key(&r.uid) {
            done.kept += 1;
            continue;
        }
        for key in ["about", "a", "b"] {
            if let Some(Field::Text(uid)) = r.fields.get_mut(key)
                && let Some(mine) = same.get(uid.as_str())
            {
                *uid = mine.clone();
            }
        }
        let current = matches!(r.fields.get("valid_to"), None | Some(Field::Null));
        let statement = match r.kind.as_str() {
            "fact" => Some((text(&r, "about"), text(&r, "text"))),
            "relation" => Some((format!("{} {}", text(&r, "a"), text(&r, "b")), text(&r, "kind"))),
            _ => None,
        };
        if current && statement.is_some_and(|s| said.contains(&s)) {
            done.kept += 1;
            continue;
        }
        out.push(r);
    }
    out
}

/// The notes this Mac doesn't have; one with the same name here stays.
fn add_notes(a: &Assistant, from: &Path, done: &mut Imported) {
    let (theirs, Some(mine)) = (from.join("brain"), a.notes.folder()) else { return };
    let mut files = Vec::new();
    markdown(&theirs, &theirs, &mut files);
    for (rel, file) in files {
        if mine.join(&rel).exists() {
            done.notes_kept += 1;
            continue;
        }
        let Ok(text) = fs::read_to_string(&file) else { continue };
        if a.notes.write(&rel, &text, "Import from another Mac").is_ok() {
            done.notes += 1;
        }
    }
}

/// Every note under `dir`, by its path from `root`: not the index (each
/// Mac writes its own) nor hidden folders (the git history).
fn markdown(root: &Path, dir: &Path, out: &mut Vec<(String, std::path::PathBuf)>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            markdown(root, &path, out);
        } else if name.ends_with(".md") && name != "index.md"
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push((rel.to_string_lossy().into_owned(), path));
        }
    }
}

/// The screenshots the conversations show, the ones not here; and the
/// meetings' settings, when this Mac has none.
fn add_shots(a: &Assistant, from: &Path, done: &mut Imported) -> Result<(), String> {
    let Some(dir) = a.dir() else { return Ok(()) };
    let meetings = from.join("meetings").join("settings.json");
    if meetings.is_file() && !dir.join("meetings").join("settings.json").exists() {
        copy_file(&meetings, &dir.join("meetings").join("settings.json"))?;
    }
    for entry in fs::read_dir(from.join("shots")).into_iter().flatten().flatten() {
        let to = dir.join("shots").join(entry.file_name());
        if entry.path().is_file() && !to.exists() {
            copy_file(&entry.path(), &to)?;
            done.shots += 1;
        }
    }
    Ok(())
}

/// A copy that keeps the file's time: the meetings and clips are told
/// apart from a changed one by their files' sizes and times.
fn copy_file(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::copy(from, to).map_err(|e| format!("{}: {e}", from.display()))?;
    if let Ok(time) = fs::metadata(from).and_then(|m| m.modified()) {
        let _ = fs::File::options().write(true).open(to).and_then(|f| f.set_modified(time));
    }
    Ok(())
}

/// A folder with what's in it, but no hidden folders (`brain/.git`).
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    for entry in fs::read_dir(from).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let path = entry.path();
        if path.is_dir() {
            if !name.to_string_lossy().starts_with('.') {
                copy_tree(&path, &to.join(&name))?;
            }
        } else if path.is_file() {
            copy_file(&path, &to.join(&name))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mac(dir: &Path) -> (Arc<Assistant>, Vec<Arc<dyn Store>>) {
        let a = Arc::new(Assistant::open(Some(dir.to_path_buf()), Arc::new(Timers::open(Some(dir.join("timers.json"))))));
        let watchers = Arc::new(Watchers::open(Some(dir.join("watchers.json"))));
        let stores = super::super::synced::stores(&a, Some(watchers));
        (a, stores)
    }

    fn facts(a: &Assistant) -> Vec<String> {
        let mut t: Vec<String> = a.memory.graph().facts.into_iter().filter(|f| f.to.is_none()).map(|f| f.text).collect();
        t.sort();
        t
    }

    #[test]
    fn an_import_adds_what_is_missing_and_keeps_what_is_here() {
        let (da, db, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, _) = mac(da.path());
        let (b, sb) = mac(db.path());

        // A: Marco, two facts about him, one about the user, a task, a
        // conversation, a meeting, a name of its own.
        a.memory.relate_tool("Marco", "friend", None, None).unwrap();
        a.memory.remember("Marco plays the drums", Some("Marco"), "notes", false, false, None).unwrap();
        a.memory.remember("Marco lives in Turin", Some("Marco"), "notes", false, false, None).unwrap();
        a.memory.remember("Likes tea", None, "about", false, false, None).unwrap();
        a.tasks.call_tool(&json!({"action": "add", "name": "Issues", "what": "sum up my issues", "repeat": "daily", "at": "09:00"})).unwrap();
        a.tasks.call_tool(&json!({"action": "add", "name": "Mail", "what": "from A", "repeat": "daily", "at": "08:00"})).unwrap();
        *a.log.lock().unwrap() = vec![super::super::ChatLine { at: 1, from: "you".into(), text: "hello from A".into(), channel: super::super::Channel::Text, actions: Vec::new() }];
        let chat = a.archive.current();
        a.new_conversation();
        let meeting = da.path().join("meetings/20261201-100000");
        fs::create_dir_all(&meeting).unwrap();
        fs::write(meeting.join("meeting.json"), r#"{"state":"done"}"#).unwrap();
        fs::write(meeting.join("mic.m4a"), [9u8; 1000]).unwrap();
        let mut s = a.settings();
        s.name = "Kuro".into();
        a.set_settings(s).unwrap();
        fs::create_dir_all(da.path().join("shots")).unwrap();
        fs::write(da.path().join("shots/1.jpg"), [1u8, 2]).unwrap();

        // B: its own Marco with one of the same facts, its own Mail task and name.
        b.memory.relate_tool("Marco", "friend", None, None).unwrap();
        b.memory.remember("Marco plays the drums", Some("Marco"), "notes", false, false, None).unwrap();
        b.tasks.call_tool(&json!({"action": "add", "name": "Mail", "what": "from B", "repeat": "daily", "at": "07:00"})).unwrap();
        let mut s = b.settings();
        s.name = "Shiro".into();
        b.set_settings(s).unwrap();
        // What B had has gone to iCloud already.
        for store in &sb {
            let r = store.changes(10_000);
            store.sent(&r);
        }

        export(&a, out.path()).unwrap();
        let done = import(&b, &sb, out.path()).unwrap();

        assert_eq!(facts(&b), vec!["Likes tea", "Marco lives in Turin", "Marco plays the drums"], "added, not doubled");
        assert_eq!(b.memory.entities().iter().filter(|e| e.name == "Marco").count(), 1, "one Marco");
        assert_eq!(b.memory.matching("Turin")[0].about, b.memory.find("Marco"));
        assert_eq!(b.memory.entities().iter().filter(|e| e.is_user).count(), 1);
        let tasks: Vec<(String, String)> = b.tasks.list().into_iter().map(|t| (t.task.name, t.task.what)).collect();
        assert!(tasks.contains(&("Issues".into(), "sum up my issues".into())));
        assert!(tasks.contains(&("Mail".into(), "from B".into())), "B's own stays: {tasks:?}");
        assert_eq!(b.settings().name, "Shiro", "a setting here is kept");
        assert_eq!(b.conversation(&chat).unwrap().lines[0].text, "hello from A");
        assert_eq!(fs::read(db.path().join("meetings/20261201-100000/mic.m4a")).unwrap().len(), 1000);
        assert!(db.path().join("shots/1.jpg").exists());
        assert!(done.kept > 0 && done.added["fact"] == 2, "{done:?}");

        // Everything goes to iCloud again, what came included.
        let queued: usize = sb.iter().map(|s| s.changes(10_000).len()).sum();
        assert!(queued >= 8, "{queued}");

        // A second import adds nothing.
        for store in &sb {
            let r = store.changes(10_000);
            store.sent(&r);
        }
        let again = import(&b, &sb, out.path()).unwrap();
        assert!(again.added.is_empty(), "{again:?}");
    }
}

