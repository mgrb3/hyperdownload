//! "Move to folder…" for finished downloads. A web download's file is moved and the list keeps its new place. A torrent is taken
//! off the engine's list, its files are moved, and it is added again for the same files in the new folder, so it goes on sharing.
//! Nothing is ever written over, and when something fails the files go back to where they were.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use gpui::*;
use serde_json::{Value, json};

use crate::client::{Client, Places};
use crate::downloads::Downloads;
use crate::model::{Filter, Row};

/// Where moved web downloads are now, by their id: the engine keeps the place it wrote them to.
const MOVED: &str = "window-moved.json";

pub fn moved(data: &Path) -> Value { crate::client::read(&data.join(MOVED)).unwrap_or_default() }

pub fn can_move(row: &Row) -> bool {
    row.group() == Filter::Finished && !row.deleted && if row.torrent { !row.source.is_empty() && !row.folder.is_empty() } else { row.file.is_some() }
}

fn exists(path: &Path) -> bool { path.symlink_metadata().is_ok() }

fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    if !from.is_dir() {
        let bytes = std::fs::copy(from, to)?;
        return if bytes == from.metadata()?.len() { Ok(()) } else { Err(std::io::Error::other("the copy is not complete")) };
    }
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        copy(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

fn delete(path: &Path) -> std::io::Result<()> {
    if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }
}

/// One file or folder. Between drives it is copied first, and the old one goes only when the copy is whole.
fn one(from: &Path, to: &Path) -> Result<(), String> {
    let say = |e: std::io::Error| format!("Could not move {}. {e}", from.display());
    if exists(to) { return Err(format!("{} is already there.", to.display())); }
    if let Some(dir) = to.parent() { std::fs::create_dir_all(dir).map_err(say)?; }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            if let Err(e) = copy(from, to) {
                let _ = delete(to);
                return Err(say(e));
            }
            // (an old file that cannot be removed stays; the new one is whole)
            let _ = delete(from);
            Ok(())
        }
        Err(e) => Err(say(e)),
    }
}

/// All of them or none.
fn all(moves: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    if let Some((_, taken)) = moves.iter().find(|(_, to)| exists(to)) { return Err(format!("{} is already there.", taken.display())); }
    for (i, (from, to)) in moves.iter().enumerate() {
        if let Err(e) = one(from, to) {
            for (from, to) in moves[..i].iter().rev() { let _ = one(to, from); }
            return Err(e);
        }
    }
    Ok(())
}

/// Where the files of a torrent go, and the folder it lies in then. A folder with the torrent's name goes along: the engine looks
/// for each file at its place in the torrent.
fn plan(files: &[PathBuf], dir: &Path, name: &str, count: usize, to: &Path) -> Option<(Vec<(PathBuf, PathBuf)>, PathBuf)> {
    let own = count > 1 && dir.file_name().is_some_and(|n| n == name);
    let root = if own { to.join(name) } else { to.to_path_buf() };
    let moves = files.iter().map(|f| Some((f.clone(), root.join(f.strip_prefix(dir).ok()?)))).collect::<Option<Vec<_>>>()?;
    Some((moves, root))
}

/// The options that put a torrent's files into `root` itself: the engine gives several files a folder with the torrent's name.
fn folder_options(root: &Path, name: &str, count: usize) -> Value {
    if count > 1 {
        if root.file_name().is_some_and(|n| n == name) && let Some(parent) = root.parent() { return json!({ "dir": parent }); }
        return json!({ "dir": root, "hd-own-folder": "false" });
    }
    json!({ "dir": root })
}

fn torrent(client: &Client, places: &Places, gid: &str, to: &Path) -> Result<String, String> {
    let v = client.rpc("aria2.tellStatus", vec![json!(gid)])?;
    let hash = v["infoHash"].as_str().filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit())).ok_or("The torrent is not ready yet.")?;
    let dir = PathBuf::from(v["dir"].as_str().unwrap_or_default());
    if !dir.is_absolute() { return Err("The torrent's folder is not known.".into()); }
    let name = v["bittorrent"]["info"]["name"].as_str().unwrap_or_default().to_owned();
    let listed = v["files"].as_array().ok_or("The torrent's files are not known.")?;
    let (mut files, mut chosen) = (Vec::new(), Vec::new());
    for f in listed.iter().filter(|f| f["selected"] != "false") {
        let path = Path::new(f["path"].as_str().unwrap_or_default());
        if path.components().any(|c| !matches!(c, Component::Normal(_))) { return Err("The torrent has a file with an unusual path.".into()); }
        chosen.push(f["index"].as_str().unwrap_or_default().to_owned());
        let path = dir.join(path);
        if exists(&path) { files.push(path); }
    }
    if files.is_empty() { return Err("The files are not there any more.".into()); }
    let (moves, root) = plan(&files, &dir, &name, listed.len(), to).ok_or("The torrent has a file outside its folder.")?;
    if root == dir { return Err("The files are already in this folder.".into()); }
    if let Some((_, taken)) = moves.iter().find(|(_, to)| exists(to)) { return Err(format!("{} is already there.", taken.display())); }
    // The engine's own copy of the .torrent: with it nothing has to be asked of other peers. Without it the torrent is left alone.
    let meta = std::fs::read(places.data.join("torrent").join("session").join(format!("{hash}.torrent")))
        .map_err(|_| "The engine’s copy of the .torrent was not found, so it could not go on sharing.")?;
    let meta = base64::engine::general_purpose::STANDARD.encode(meta);
    let trackers = client.rpc("hd.trackers", vec![json!(gid)]).ok().and_then(|t| t.as_array().cloned());
    let paused = v["status"] == "paused" || v["status"] == "complete";
    let add = |root: &Path| -> Result<String, String> {
        let mut options = folder_options(root, &name, listed.len());
        options["hd-ask-files"] = json!("false");
        options["select-file"] = json!(chosen.join(","));
        if paused { options["pause"] = json!("true"); }
        let gid = client.rpc("aria2.addTorrent", vec![json!(meta), json!([]), options])?.as_str().unwrap_or_default().to_owned();
        let Some(trackers) = &trackers else { return Ok(gid) };
        // (it has a list once it has become a torrent; its own are there then, and a private one takes no others)
        for _ in 0..50 {
            if let Ok(Value::Array(own)) = client.rpc("hd.trackers", vec![json!(gid)]) {
                let more: Vec<_> = trackers.iter().filter(|t| !own.contains(t)).collect();
                if !more.is_empty() { let _ = client.rpc("hd.addTrackers", vec![json!(gid), json!(more)]); }
                // (the id it keeps from now on; the first one was for the adding)
                let now = client.rpc("aria2.tellStatus", vec![json!(gid)]).ok().and_then(|v| v["gid"].as_str().map(str::to_owned));
                return Ok(now.unwrap_or(gid));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(gid)
    };
    client.rpc("aria2.remove", vec![json!(gid)])?;
    // (until it is off the list it holds its files)
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until && client.rpc("aria2.tellStatus", vec![json!(gid)]).is_ok() { std::thread::sleep(Duration::from_millis(60)); }
    if let Err(e) = all(&moves) {
        return Err(match add(&dir) { Ok(_) => e, Err(again) => format!("{e} It could not be added again: {again}") });
    }
    // the folders it leaves empty, never one with something in it
    let mut old: Vec<&Path> = moves.iter().flat_map(|(f, _)| f.ancestors().skip(1).take_while(|a| a.starts_with(&dir) && (*a != dir || root != to))).collect();
    old.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    old.dedup();
    for folder in old { let _ = std::fs::remove_dir(folder); }
    add(&root).map_err(|e| format!("The files were moved to {}, but the torrent could not be added again. {e}", root.display()))
}

fn web(data: &Path, gid: &str, file: &Path, to: &Path) -> Result<PathBuf, String> {
    let target = to.join(file.file_name().ok_or("The file has no name.")?);
    if target == file { return Err("The file is already in this folder.".into()); }
    one(file, &target)?;
    let mut v = moved(data);
    if !v.is_object() { v = json!({}); }
    v[gid] = json!(target);
    crate::own_look::put(&data.join(MOVED), &v).map_err(|e| format!("The file was moved to {}, but the list could not be changed. {e}", target.display()))?;
    Ok(target)
}

impl Downloads {
    pub fn move_to_folder(&mut self, gid: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.moving.is_some() { return; }
        let picked = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Move here".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(to) = paths.into_iter().next() else { return };
            let Ok(Some((client, places, torrent_row, file, category))) = this.update(cx, |v, cx| {
                let row = v.state.rows.iter().find(|r| r.gid == gid).filter(|r| can_move(r))?;
                let found = (v.client.clone()?, v.places.clone(), row.torrent, row.file.clone(), v.categories.of(row).map(|c| c.id.clone()));
                v.moving = Some(row.name.clone());
                v.error = None;
                cx.notify();
                Some(found)
            }) else { return };
            let result = cx.background_spawn(async move {
                if torrent_row { torrent(&client, &places, &gid, &to).map(|new| format!("gid:{new}")) }
                else { web(&places.data, &gid, &file.ok_or("The file is not known.")?, &to).map(|file| crate::categories::path_key(&file)) }
            }).await;
            let _ = this.update(cx, |v, cx| {
                v.moving = None;
                match result {
                    // (it is remembered by the id and by the place, and one of them is another now)
                    Ok(key) => if let Some(category) = category { v.keep_category(key, category, cx); },
                    Err(e) => v.error = Some(e),
                }
                cx.notify();
            });
        }).detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // (gpui has a `test` of its own)
    use core::prelude::v1::test;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hd-move-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("to")).unwrap();
        dir
    }

    #[test]
    fn a_torrent_keeps_its_places_and_its_own_folder() {
        let (dir, to) = (Path::new(r"C:\d\Show"), Path::new(r"E:\n"));
        let files = [dir.join("a.mkv"), dir.join("Subs").join("a.srt")];
        let (moves, root) = plan(&files, dir, "Show", 3, to).unwrap();
        assert_eq!(root, to.join("Show"));
        assert_eq!(moves[1].1, to.join("Show").join("Subs").join("a.srt"));
        assert_eq!(folder_options(&root, "Show", 3), json!({"dir": to}));
        let (moves, root) = plan(&files, dir, "Other", 3, to).unwrap();
        assert_eq!((moves[0].1.clone(), folder_options(&root, "Other", 3)), (to.join("a.mkv"), json!({"dir": to, "hd-own-folder": "false"})));
        assert!(plan(&[PathBuf::from(r"C:\x")], dir, "Show", 1, to).is_none());
    }

    #[test]
    fn nothing_is_written_over_and_a_failure_puts_the_files_back() {
        let dir = folder("back");
        for f in ["a", "b"] { std::fs::write(dir.join(f), f).unwrap(); }
        let to = dir.join("to");
        let moves = ["a", "b"].map(|f| (dir.join(f), to.join(f)));
        std::fs::write(to.join("b"), "other").unwrap();
        assert!(all(&moves).is_err());
        assert!(dir.join("a").is_file());
        std::fs::remove_file(to.join("b")).unwrap();
        // the second is gone when its turn comes
        std::fs::remove_file(dir.join("b")).unwrap();
        assert!(all(&moves).is_err());
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"a");
        std::fs::write(dir.join("b"), "b").unwrap();
        all(&moves).unwrap();
        assert!(!dir.join("a").exists() && to.join("b").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_moved_web_download_is_found_at_its_new_place() {
        let dir = folder("web");
        std::fs::write(dir.join("f.zip"), "x").unwrap();
        web(&dir, "0000000000000001", &dir.join("f.zip"), &dir.join("to")).unwrap();
        assert_eq!(moved(&dir)["0000000000000001"], json!(dir.join("to").join("f.zip")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_between_drives_is_whole() {
        let dir = folder("copy");
        std::fs::create_dir_all(dir.join("s").join("t")).unwrap();
        std::fs::write(dir.join("s").join("t").join("f"), "abc").unwrap();
        copy(&dir.join("s"), &dir.join("to").join("s")).unwrap();
        assert_eq!(std::fs::read(dir.join("to").join("s").join("t").join("f")).unwrap(), b"abc");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
