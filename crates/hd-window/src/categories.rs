//! The user's own categories. rustyfiles keeps them in `hyperdownload-categories.json`, beside hyperdownload's data folder, and
//! its downloads page has the same ones: both programs read that one file again when it changed. What this window does not know in
//! it is written back as it was.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::*;
use rf_ui::{FluentBuilder as _, Icon, IconName as I, h_flex, v_flex};
use rf_ui::tokens::{BORDER, icon, space, typography as ty};
use serde_json::{Value, json};

use crate::ask::{Field, Question};
use crate::client::Places;
use crate::downloads::Downloads;
use crate::look::Palette;
use crate::model::{Filter, Row};
use crate::view::button;

/// The colours rustyfiles offers for a category.
const COLORS: [u32; 8] = [0x0A84FF, 0xBF5AF2, 0xFF453A, 0x30D158, 0xFF9F0A, 0xFFD60A, 0x64D2FF, 0x8E8E93];

#[derive(Clone, Debug, PartialEq)]
pub struct Category {
    pub id: String,
    pub name: String,
    pub color: u32,
    pub folder: Option<PathBuf>,
    extensions: Vec<String>,
    urls: Vec<String>,
    keywords: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Store {
    pub list: Vec<Category>,
    assigned: HashMap<String, String>,
}

/// The ones rustyfiles starts with, while there is no file yet.
fn first_ones() -> Value {
    let one = |id: &str, name: &str, color: u32, extensions: &[&str]| json!({
        "id": id, "name": name, "color": color, "folder": null, "extensions": extensions, "urls": [], "keywords": [],
        "subfolder_mode": "", "auto_save": false, "auto_extract": null,
    });
    json!({ "categories": [
        one("apps", "Apps", COLORS[0], &["exe", "msi", "msix", "iso", "apk"]),
        one("games", "Games", COLORS[1], &[]),
        one("videos", "Videos", COLORS[2], &["mp4", "mkv", "avi", "mov", "webm"]),
        one("music", "Music", COLORS[3], &["mp3", "flac", "wav", "ogg", "m4a", "opus"]),
        one("archives", "Archives", COLORS[4], &["zip", "7z", "rar", "tar", "gz", "xz"]),
        one("docs", "Documents", COLORS[6], &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "epub"]),
    ], "assignments": {}, "last_category": null })
}

fn file(places: &Places) -> PathBuf {
    let beside = places.data.parent().filter(|_| places.rustyfiles.is_some()).unwrap_or(&places.data);
    beside.join("hyperdownload-categories.json")
}

/// The file's content; `None` when it is there and cannot be read (it is not written over then).
fn load(path: &Path) -> Option<Value> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok().filter(|v| v["categories"].is_array()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(first_ones()),
        Err(_) => None,
    }
}

pub fn path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    format!("path:{}", s.trim_end_matches('\\').to_ascii_lowercase())
}

/// The names rustyfiles may keep a row's category under.
fn keys(row: &Row) -> Vec<String> {
    let mut keys = vec![format!("gid:{}", row.gid)];
    if let Some(file) = &row.file {
        keys.push(path_key(file));
    } else if row.torrent && !row.folder.is_empty() && !row.raw.is_empty() {
        let folder = Path::new(&row.folder);
        keys.push(path_key(&folder.join(&row.raw)));
        if folder.file_name().is_some_and(|n| n == row.raw.as_str()) { keys.push(path_key(folder)); }
    }
    keys
}

impl Store {
    fn parse(v: &Value) -> Self {
        let words = |v: &Value| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        Self {
            list: v["categories"].as_array().into_iter().flatten().filter_map(|c| Some(Category {
                id: c["id"].as_str()?.to_owned(), name: c["name"].as_str()?.to_owned(),
                color: c["color"].as_u64().unwrap_or(0x8E8E93) as u32 & 0xFF_FFFF,
                folder: c["folder"].as_str().filter(|s| !s.is_empty()).map(PathBuf::from),
                extensions: words(&c["extensions"]), urls: words(&c["urls"]), keywords: words(&c["keywords"]),
            })).collect(),
            assigned: v["assignments"].as_object().into_iter().flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect(),
        }
    }

    /// `None` keeps the ones that are shown.
    pub fn read(places: &Places) -> Option<Self> { load(&file(places)).map(|v| Self::parse(&v)) }

    /// The category of a download that is being added: the chosen category, else the one whose rules fit.
    pub fn for_new(&self, chosen: Option<&String>, name: &str, link: &str) -> Option<String> {
        chosen.and_then(|id| self.find(id)).or_else(|| self.fits(name, link)).map(|c| c.id.clone())
    }

    pub fn find(&self, id: &str) -> Option<&Category> { self.list.iter().find(|c| c.id == id) }

    pub fn of(&self, row: &Row) -> Option<&Category> {
        keys(row).iter().find_map(|k| self.assigned.get(k)).and_then(|id| self.find(id))
    }

    /// The finished ones whose category is only kept by their id. rustyfiles drops an id that no longer downloads and goes by
    /// the file's place, so that is kept too.
    fn without_a_place(&self, rows: &[Row]) -> Vec<(Vec<String>, Option<String>)> {
        rows.iter().filter(|r| r.group() == Filter::Finished && !r.deleted).filter_map(|r| {
            let mut keys = keys(r);
            let id = self.assigned.get(&keys.remove(0))?;
            (!keys.is_empty() && !keys.iter().any(|k| self.assigned.contains_key(k))).then(|| (keys, Some(id.clone())))
        }).collect()
    }

    /// The category whose rules fit a new download: its site first, then a word in the name, then the file's extension.
    pub fn fits(&self, name: &str, link: &str) -> Option<&Category> {
        let rest = link.split_once("://").map_or("", |(_, s)| s).split(['?', '#']).next().unwrap_or_default().to_lowercase();
        let (host, path) = rest.split_once('/').unwrap_or((&rest, ""));
        let host = host.rsplit('@').next().unwrap_or_default().split(':').next().unwrap_or_default();
        let site = |rule: &str| {
            let rule = rule.to_lowercase();
            let (h, p) = rule.split_once('/').unwrap_or((&rule, ""));
            let h = h.trim_start_matches("www.");
            !h.is_empty() && (host == h || host.strip_suffix(h).is_some_and(|s| s.ends_with('.')))
                && (p.is_empty() || path.strip_prefix(p.trim_end_matches('/')).is_some_and(|s| s.is_empty() || s.starts_with('/')))
        };
        let low = name.to_lowercase();
        let ext = low.rsplit_once('.').map_or("", |(_, e)| e);
        self.list.iter().find(|c| c.urls.iter().any(|r| site(r)))
            .or_else(|| self.list.iter().find(|c| c.keywords.iter().any(|k| !k.trim().is_empty() && low.contains(&k.trim().to_lowercase()))))
            .or_else(|| self.list.iter().find(|c| !ext.is_empty() && c.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))))
    }
}

/// Reads the file, changes it and puts it back whole.
fn change(places: &Places, edit: impl FnOnce(&mut Value)) -> Result<Store, String> {
    let path = file(places);
    let mut v = load(&path).ok_or("The categories file could not be read. Nothing was changed.")?;
    edit(&mut v);
    let store = Store::parse(&v);
    crate::own_look::put(&path, &v).map_err(|e| format!("Could not save the categories. {e}"))?;
    Ok(store)
}

pub fn assign(places: &Places, entries: Vec<(Vec<String>, Option<String>)>) -> Result<Store, String> {
    change(places, |v| {
        if !v["assignments"].is_object() { v["assignments"] = json!({}); }
        let Some(all) = v["assignments"].as_object_mut() else { return };
        for (keys, id) in entries {
            for key in keys {
                match &id {
                    Some(id) => { all.insert(key, json!(id)); }
                    None => { all.remove(&key); }
                }
            }
        }
    })
}

fn new_id(name: &str, list: &[Value]) -> String {
    let base: String = name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>().trim_matches('-').chars().take(24).collect();
    let base = if base.is_empty() { "cat".to_string() } else { base };
    let free = |id: &String| !list.iter().any(|c| c["id"] == id.as_str());
    if free(&base) { return base; }
    (2..).map(|n| format!("{base}-{n}")).find(free).unwrap()
}

fn words(text: &str) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for word in text.split([',', ';']).map(str::trim).filter(|w| !w.is_empty()) {
        if !all.iter().any(|w| w.eq_ignore_ascii_case(word)) { all.push(word.to_owned()); }
    }
    all
}

pub fn dot(color: u32) -> Div { div().size(rems(0.625)).flex_none().rounded_full().bg(rgb(color)) }

impl Downloads {
    pub fn take_categories(&mut self, store: Store, cx: &mut Context<Self>) {
        if self.categories == store { return; }
        self.categories = store;
        if self.category.as_ref().is_some_and(|id| self.categories.find(id).is_none()) { self.category = None; }
        self.rebuild(false, cx);
    }

    pub fn keep_places(&mut self, cx: &mut Context<Self>) {
        let entries = self.categories.without_a_place(&self.state.rows);
        // (once for the same ones: a file that cannot be written is not tried at every look)
        if entries.is_empty() || entries == self.placed { return; }
        self.placed = entries.clone();
        self.save_categories(move |places| assign(places, entries), cx);
    }

    fn save_categories(&mut self, work: impl FnOnce(&Places) -> Result<Store, String> + Send + 'static, cx: &mut Context<Self>) {
        let places = self.places.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { work(&places) }).await;
            let _ = this.update(cx, |v, cx| match result {
                Ok(store) => v.take_categories(store, cx),
                Err(e) => { v.error = Some(e); cx.notify(); }
            });
        }).detach();
    }

    pub fn set_category(&mut self, id: String, cx: &mut Context<Self>) {
        self.set_filter(Filter::All, cx);
        self.category = Some(id);
        self.rebuild(true, cx);
    }

    /// Puts the row, or all selected ones when it is one of them, into a category.
    pub fn assign_category(&mut self, gid: &str, id: Option<String>, cx: &mut Context<Self>) {
        let all = self.selected.contains(gid);
        let entries = self.state.rows.iter().filter(|r| if all { self.selected.contains(&r.gid) } else { r.gid == gid })
            .map(|r| (keys(r), id.clone())).collect();
        self.save_categories(move |places| assign(places, entries), cx);
    }

    /// A download that was just added. A torrent gets another id when the engine has taken it in, so it is asked for that one.
    pub fn categorise_new(&mut self, gid: String, id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.save_categories(move |places| {
            let mut keys = vec![format!("gid:{gid}")];
            for _ in 0..10 {
                let now = client.as_ref().and_then(|c| c.rpc("aria2.tellStatus", vec![json!(gid)]).ok())
                    .and_then(|v| v["gid"].as_str().map(str::to_owned));
                if let Some(now) = now.filter(|now| *now != gid) { keys.push(format!("gid:{now}")); break; }
                if !gid.starts_with("6164") { break; }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            assign(places, vec![(keys, Some(id))])
        }, cx);
    }

    pub fn keep_category(&mut self, key: String, id: String, cx: &mut Context<Self>) {
        self.save_categories(move |places| assign(places, vec![(vec![key], Some(id))]), cx);
    }

    pub fn edit_category(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let old = id.as_ref().and_then(|id| self.categories.find(id)).cloned();
        if id.is_some() && old.is_none() { return; }
        let text = |words: Option<&Vec<String>>| words.map(|w| w.join(", ")).unwrap_or_default();
        let fields = vec![
            Field::new("Name", old.as_ref().map(|c| c.name.clone()).unwrap_or_default()),
            Field::new("Folder (optional)", old.as_ref().and_then(|c| c.folder.as_ref()).map(|f| f.display().to_string()).unwrap_or_default()),
            Field::new("File types, such as mkv, mp4", text(old.as_ref().map(|c| &c.extensions))),
            Field::new("Sites, such as example.com", text(old.as_ref().map(|c| &c.urls))),
            Field::new("Words in the name", text(old.as_ref().map(|c| &c.keywords))),
        ];
        let color = Rc::new(Cell::new(old.as_ref().map_or(COLORS[self.categories.list.len() % COLORS.len()], |c| c.color)));
        let delete = Rc::new(Cell::new(false));
        let (shown, gone, is_old) = (color.clone(), delete.clone(), old.is_some());
        let extra = Rc::new(move |p: Palette| {
            let mut colors = h_flex().gap(space::XS).flex_wrap();
            for (i, c) in COLORS.into_iter().enumerate() {
                let pick = shown.clone();
                colors = colors.child(button(("color", i), "Color", p).size(rems(1.75))
                    .when(shown.get() == c, |d| d.border_color(p.text)).child(dot(c).size(rems(1.)))
                    .on_click(move |_, window, _| { pick.set(c); window.refresh(); }));
            }
            let flip = gone.clone();
            v_flex().gap(space::XS).child(colors).when(is_old, |d| d.child(h_flex().child(
                button("delete-category", "Delete this category. The downloads stay.", p).h(rems(2.)).px(space::XS)
                    .when(gone.get(), |d| d.text_color(p.danger))
                    .child(Icon::new(if gone.get() { I::SquareCheck } else { I::Square }).size(icon::MD)).child("Delete this category")
                    .on_click(move |_, window, _| { flip.set(!flip.get()); window.refresh(); }))))
        });
        let question = Question {
            title: if is_old { "Edit category" } else { "New category" }, ok: "Save",
            hint: "New downloads that fit the file types, sites or words go into this category.", fields, extra: Some(extra),
        };
        let once = RefCell::new(id);
        self.ask(question, window, cx, move |v, texts, cx| {
            let [name, folder, types, sites, keywords] = texts.try_into().unwrap_or_default();
            let remove = delete.get();
            if name.is_empty() && !remove { return Err("Give the category a name."); }
            if !folder.is_empty() && !Path::new(&folder).is_absolute() { return Err("Enter a full folder path."); }
            let id = once.take();
            let color = color.get();
            v.save_categories(move |places| change(places, |all| {
                if remove {
                    let id = id.unwrap_or_default();
                    if let Some(list) = all["categories"].as_array_mut() { list.retain(|c| c["id"] != id.as_str()); }
                    if let Some(map) = all["assignments"].as_object_mut() { map.retain(|_, v| *v != id.as_str()); }
                    return;
                }
                let Some(list) = all["categories"].as_array_mut() else { return };
                let at = id.and_then(|id| list.iter().position(|c| c["id"] == id.as_str())).unwrap_or_else(|| {
                    let mut new = first_ones()["categories"][1].take();
                    new["id"] = json!(new_id(&name, list));
                    list.push(new);
                    list.len() - 1
                });
                let c = &mut list[at];
                c["name"] = json!(name);
                c["color"] = json!(color);
                c["folder"] = if folder.is_empty() { Value::Null } else { json!(folder) };
                c["extensions"] = json!(words(&types).iter().map(|e| e.trim_start_matches(['*', '.']).to_lowercase()).collect::<Vec<_>>());
                c["urls"] = json!(words(&sites).iter().map(|u| u.split_once("://").map_or(u.as_str(), |(_, s)| s)
                    .trim_start_matches("www.").trim_end_matches('/').to_lowercase()).collect::<Vec<_>>());
                c["keywords"] = json!(words(&keywords));
            }), cx);
            Ok(())
        });
    }

    /// The sidebar's rows below the file types.
    pub fn category_rows(&self, compact: bool, cx: &Context<Self>) -> Vec<AnyElement> {
        let p = self.look.palette;
        let mut out = vec![div().h(BORDER).flex_shrink_0().mx(space::XS).my(space::SM).bg(p.divider).into_any_element()];
        if !compact {
            out.push(ty::CAPTION.apply(div()).px(space::SM).pb(space::XS).text_color(p.secondary).child("Categories").into_any_element());
        }
        for (ix, c) in self.categories.list.iter().enumerate() {
            let count = self.state.rows.iter().filter(|r| self.categories.of(r).is_some_and(|x| x.id == c.id)).count();
            let selected = self.category.as_ref() == Some(&c.id);
            let (id, edit, menu) = (c.id.clone(), c.id.clone(), c.id.clone());
            out.push(button(("category", ix), format!("{} · {count}   Right-click to edit", c.name), p).aria_selected(selected)
                .w_full().h(rems(2.125)).relative()
                .when(selected, |d| d.bg(p.selection).child(div().absolute().left_0().w(px(2.)).h(rems(1.)).rounded_full().bg(p.accent)))
                .when(!compact, |d| d.px(space::SM).gap(space::SM).justify_start())
                .child(h_flex().size(icon::MD).flex_none().justify_center().child(dot(c.color)))
                .when(!compact, |d| d.child(div().flex_1().min_w_0().truncate().child(c.name.clone())))
                .when(!compact && selected, |d| d.child(button(("edit-category", ix), "Edit category", p).size(rems(1.5))
                    .child(Icon::new(I::Pencil).size(icon::SM).text_color(p.secondary))
                    .on_click(cx.listener(move |v, _, window, cx| {
                        cx.stop_propagation();
                        v.edit_category(Some(edit.clone()), window, cx);
                    }))))
                .when(!compact, |d| d.child(ty::CAPTION.apply(div()).text_color(p.secondary).child(count.to_string())))
                .on_mouse_down(MouseButton::Right, cx.listener(move |v, _, window, cx| v.edit_category(Some(menu.clone()), window, cx)))
                .on_click(cx.listener(move |v, _, window, cx| {
                    v.set_category(id.clone(), cx);
                    v.focus.focus(window, cx);
                })).into_any_element());
        }
        out.push(button("new-category", "New category", p).w_full().h(rems(2.125)).text_color(p.secondary)
            .when(!compact, |d| d.px(space::SM).gap(space::SM).justify_start())
            .child(Icon::new(I::Plus).size(icon::MD)).when(!compact, |d| d.child("New category"))
            .on_click(cx.listener(|v, _, window, cx| v.edit_category(None, window, cx))).into_any_element());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // (gpui has a `test` of its own)
    use core::prelude::v1::test;

    fn places() -> Places {
        let root = std::env::temp_dir().join(format!("hd-categories-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("hyperdownload")).unwrap();
        Places { data: root.join("hyperdownload"), downloads: root.clone(), engine: root.clone(), rustyfiles: Some(root) }
    }

    #[test]
    fn a_change_keeps_what_rustyfiles_wrote_and_never_replaces_a_file_it_cannot_read() {
        let places = places();
        let path = file(&places);
        std::fs::write(&path, json!({"categories":[{"id":"anime","name":"Anime","color":1,"auto_save":true,"later":7}],
            "assignments":{"gid:1":"anime"},"last_category":"anime","new":1}).to_string()).unwrap();
        let store = assign(&places, vec![(vec!["gid:2".into(), "path:c:\\a".into()], Some("anime".into())), (vec!["gid:1".into()], None)]).unwrap();
        assert_eq!(store.assigned.len(), 2);
        let v = load(&path).unwrap();
        assert_eq!((v["new"].as_u64(), v["categories"][0]["later"].as_u64(), v["last_category"].as_str()), (Some(1), Some(7), Some("anime")));
        assert_eq!(v["assignments"], json!({"gid:2":"anime","path:c:\\a":"anime"}));
        std::fs::write(&path, "{ half").unwrap();
        assert!(assign(&places, vec![]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{ half");
        std::fs::remove_dir_all(places.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_finished_download_keeps_its_category_by_its_place_too() {
        let state = crate::model::Snapshot::parse(&json!({"options":{},"downloads":[
            {"gid":"1","status":"complete","files":[{"path":"C:/D/a.zip"}]}, {"gid":"2","status":"active","files":[{"path":"C:/D/b.zip"}]},
            {"gid":"3","status":"complete","files":[{"path":"C:/D/c.zip"}]}]})).unwrap();
        let mut store = Store::parse(&json!({"categories":[],"assignments":{"gid:1":"x","gid:2":"x"}}));
        assert_eq!(store.without_a_place(&state.rows), [(vec!["path:c:\\d\\a.zip".to_owned()], Some("x".to_owned()))]);
        store.assigned.insert("path:c:\\d\\a.zip".into(), "y".into());
        assert!(store.without_a_place(&state.rows).is_empty());
    }

    #[test]
    fn the_site_goes_before_a_word_and_a_word_before_the_file_type() {
        let mut store = Store::parse(&first_ones());
        store.list[1].urls = vec!["example.com/games".into()];
        store.list[3].keywords = vec!["OST".into()];
        let fits = |name: &str, link: &str| store.fits(name, link).map(|c| c.id.as_str());
        assert_eq!(fits("a.mkv", "https://dl.example.com/games/a.mkv"), Some("games"));
        assert_eq!(fits("a.mkv", "https://example.com/gamesx/a.mkv"), Some("videos"));
        assert_eq!(fits("a.mkv", "https://badexample.com/games/a.mkv"), Some("videos"));
        assert_eq!(fits("Film OST.zip", ""), Some("music"));
        assert_eq!(fits("readme", ""), None);
    }

    #[test]
    fn two_categories_with_one_name_get_two_ids() {
        let list = [json!({"id":"anime"}), json!({"id":"anime-2"})];
        assert_eq!(new_id("Anime!", &list), "anime-3");
        assert_eq!(new_id("日本", &list), "cat");
    }
}
