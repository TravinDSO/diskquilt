//! The window: toolbar, treemap, dialogs and cleanup actions.

mod assist;
mod panels;

use crate::dupes;
use crate::history::{self, Stamp};
use crate::layout::{self, Item, Options, Tile};
use crate::live::{Signal, Watcher};
use crate::mcp;
use crate::protect::{Rules, Verdict};
use crate::scan::{Progress, scan, scan_with};
use crate::search::{CONTAINS, Found, search};
use crate::tree::{DUPLICATE, HARDLINK, LINK, NodeId, ROOT, Tree};
use crate::sys::{self, BIN, Bin, BinPolicy, Drive, Space};
use eframe::egui::{
    self, Align2, Button, Color32, FontId, Key, Mesh, Pos2, ProgressBar, Rect, RichText, Sense, Shape, Stroke,
    StrokeKind, Ui, pos2, text::LayoutJob, vec2,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::time::{Duration, Instant, SystemTime};

// ---- Settings --------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Debug)]
enum Coloring {
    Depth,
    Type,
    Age,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
#[serde(default)]
struct Settings {
    coloring: Coloring,
    /// Smallest block side in points: lower shows more, smaller files.
    detail: f32,
    show_free: bool,
    show_sizes: bool,
    tooltips: bool,
    animate: bool,
    live: bool,
    /// Let AI assistants on this computer query and steer the window.
    assistants: bool,
    allow_delete: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            coloring: Coloring::Depth,
            detail: 5.0,
            show_free: true,
            show_sizes: true,
            tooltips: true,
            animate: true,
            live: true,
            assistants: true,
            allow_delete: true,
        }
    }
}

// ---- State -----------------------------------------------------------------

enum Event {
    Drives(Vec<Drive>),
    Picked(Option<PathBuf>),
    Scanned { generation: u64, result: Result<Option<Tree>, String>, earlier: Vec<Stamp> },
    Changed(Changes),
    Live { generation: u64, signal: Signal },
    /// Folders that appeared while watching, now scanned.
    Arrived { generation: u64, folders: Vec<(PathBuf, Tree)> },
    Bin { root: PathBuf, bin: Bin },
    Duplicate { run: u64, group: dupes::Group },
    DuplicatesDone { run: u64 },
    Asked(mcp::Request),
}

/// Outcome of a background action on the current tree.
#[derive(Default)]
struct Changes {
    generation: u64,
    gone: Vec<PathBuf>,
    rescanned: Vec<(PathBuf, Tree)>,
    message: String,
    error: Option<String>,
}

struct Scanning {
    path: PathBuf,
    progress: Arc<Progress>,
    started: Instant,
    /// Bytes in use on the volume, when scanning all of it.
    expected: Option<u64>,
    /// Collects changes made during the scan; takes over once it is done.
    watcher: Option<Watcher>,
}

enum Dialog {
    Open,
    Setup,
    About,
    Delete(DeletePlan),
    EmptyBin,
    Error(String),
}

struct DeletePlan {
    items: Vec<PlanItem>,
    total: u64,
    hard_linked: u64,
    over_limit: Option<u64>,
    blocked: Option<String>,
    /// Why an assistant proposed this, if one did.
    reason: Option<String>,
    /// Sets of duplicates of which no copy would remain.
    last_copies: usize,
    opened: Instant,
}

struct PlanItem {
    path: PathBuf,
    size: u64,
    files: u32,
    note: Option<String>,
}

/// What the current picture was computed from.
#[derive(Clone, PartialEq)]
struct ViewKey {
    rect: Rect,
    scale: f32,
    zoom: NodeId,
    revision: u64,
    settings: Settings,
}

struct Label {
    rect: Rect,
    text: String,
    size: f32,
    centered: bool,
}

struct View {
    key: ViewKey,
    tiles: Vec<Tile>,
    mesh: Arc<Mesh>,
    labels: Vec<Label>,
}

/// A zoom in progress, drawn as the inner folder growing out of, or shrinking back
/// into, its place in the outer picture. The destination is always `App::view`.
struct Zoom {
    from: View,
    /// Where the inner folder's contents sit in the outer picture.
    slot: Rect,
    inward: bool,
    start: f64,
}

const ZOOM_SECONDS: f64 = 0.35;

pub struct App {
    settings: Settings,
    rules: Arc<Rules>,
    admin: bool,
    hwnd: isize,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    ctx: egui::Context,

    drives: Option<Vec<Drive>>,
    dialog: Option<Dialog>,
    scanning: Option<Scanning>,
    /// Label of the background action in progress.
    busy: Option<&'static str>,
    generation: u64,

    tree: Option<Tree>,
    /// Set when the tree covers a whole volume.
    volume: Option<Space>,
    bin_root: PathBuf,
    bin: Bin,
    denied: usize,
    zoom: NodeId,
    selection: Vec<NodeId>,
    revision: u64,
    view: Option<View>,
    zooming: Option<Zoom>,
    /// The last click on the picture opened something.
    click_opened: bool,
    /// Windows' own "Animation effects" switch.
    system_animations: bool,
    status: String,

    /// Generation of the scan `tree` came from.
    tree_generation: u64,
    watcher: Option<Watcher>,
    watch_failed: bool,
    /// Some changes went unseen; only a new scan is exact.
    missed: bool,
    /// Bytes that changed since the picture was last drawn from scratch.
    drift: u64,
    last_recount: Instant,
    retries: HashMap<PathBuf, u8>,

    query: String,
    found: Option<Found>,
    found_at: usize,
    focus_search: bool,

    panel: Option<Panel>,
    history: Option<PathBuf>,
    /// Earlier scans of this location, newest first.
    earlier: Vec<Stamp>,
    growth: Option<panels::GrowthView>,
    dupes: Option<panels::DupesView>,
    dupes_run: u64,

    clients: Arc<AtomicUsize>,
    last_cleanup: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Panel {
    Growth,
    Duplicates,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>) -> Self {
        let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => 0,
        };
        let settings = cc.storage.and_then(|s| eframe::get_value(s, "settings")).unwrap_or_default();
        let app = Self::with(cc.egui_ctx.clone(), hwnd, settings, history::default_dir(), start);
        let (tx, ctx) = (app.tx.clone(), app.ctx.clone());
        mcp::serve(mcp::default_address(), app.clients.clone(), move |r| {
            let _ = tx.send(Event::Asked(r));
            ctx.request_repaint();
        });
        app
    }

    fn with(
        ctx: egui::Context,
        hwnd: isize,
        settings: Settings,
        history: Option<PathBuf>,
        start: Option<PathBuf>,
    ) -> Self {
        let (tx, rx) = channel();
        let mut app = App {
            settings,
            rules: Arc::new(Rules::from_system()),
            admin: sys::is_admin(),
            hwnd,
            tx,
            rx,
            ctx,
            drives: None,
            dialog: None,
            scanning: None,
            busy: None,
            generation: 0,
            tree: None,
            volume: None,
            bin_root: PathBuf::new(),
            bin: Bin::default(),
            denied: 0,
            zoom: ROOT,
            selection: Vec::new(),
            revision: 0,
            view: None,
            zooming: None,
            click_opened: false,
            system_animations: sys::animations_enabled(),
            status: String::new(),
            tree_generation: 0,
            watcher: None,
            watch_failed: false,
            missed: false,
            drift: 0,
            last_recount: Instant::now(),
            retries: HashMap::new(),
            query: String::new(),
            found: None,
            found_at: 0,
            focus_search: false,
            panel: None,
            history,
            earlier: Vec::new(),
            growth: None,
            dupes: None,
            dupes_run: 0,
            clients: Arc::default(),
            last_cleanup: None,
        };
        match start {
            Some(path) => app.start_scan(path),
            None => app.show_open(),
        }
        app
    }

    /// Run `work` off the UI thread and deliver its event back.
    fn spawn(&self, work: impl FnOnce() -> Event + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
    }

    fn show_open(&mut self) {
        self.dialog = Some(Dialog::Open);
        self.spawn(|| Event::Drives(sys::drives()));
    }

    fn start_scan(&mut self, path: PathBuf) {
        if self.busy.is_some() {
            return;
        }
        let path = sys::resolve(path);
        self.cancel_scan();
        self.dialog = None;
        self.generation += 1;
        let generation = self.generation;
        let progress = Arc::new(Progress::default());
        let expected = sys::is_volume_root(&path)
            .then(|| sys::space(&path).map(|s| s.total - s.free))
            .flatten();
        // Start watching first, so changes made while scanning are not lost.
        let watcher = self.settings.live.then(|| self.watch(&path, generation));
        self.scanning = Some(Scanning {
            path: path.clone(),
            progress: progress.clone(),
            started: Instant::now(),
            expected,
            watcher,
        });
        let (history, admin) = (self.history.clone(), self.admin);
        self.spawn(move || {
            let result = scan(&path, &progress);
            let mut earlier = Vec::new();
            if let (Some(dir), Ok(Some(tree))) = (history, &result) {
                earlier = history::list(&dir, &path).into_iter().filter(|s| s.admin == admin).collect();
                let _ = history::save(&dir, tree, history::now(), admin);
                // Saving may have thinned out old ones.
                let left = history::list(&dir, &path);
                earlier.retain(|s| left.contains(s));
            }
            Event::Scanned { generation, result, earlier }
        });
    }

    fn watch(&self, path: &Path, generation: u64) -> Watcher {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        Watcher::start(path, move |signal| {
            let _ = tx.send(Event::Live { generation, signal });
            ctx.request_repaint();
        })
    }

    /// Change the tree while holding on to the view and selection, whose ids may move.
    fn change_tree<R>(&mut self, change: impl FnOnce(&mut Tree) -> R) -> Option<R> {
        let tree = self.tree.as_mut()?;
        let zoom = tree.path(self.zoom);
        let selected: Vec<PathBuf> = self.selection.iter().map(|&s| tree.path(s)).collect();
        let result = change(tree);
        let was = self.zoom;
        self.zoom = zoom
            .ancestors()
            .find_map(|p| tree.lookup(p).filter(|&i| tree.node(i).is_dir()))
            .unwrap_or(ROOT);
        self.selection = selected.iter().filter_map(|p| tree.lookup(p)).collect();
        if self.zoom != was {
            self.revision += 1;
        }
        Some(result)
    }

    fn live(&mut self, signal: Signal) {
        let updates = match signal {
            Signal::Updates(u) => u,
            Signal::Missed => return self.missed = true,
            Signal::Unavailable => {
                self.watcher = None;
                self.watch_failed = true;
                return;
            }
        };
        let bins = sys::bin_dirs(&self.bin_root);
        if updates.iter().any(|(d, _)| bins.iter().any(|b| d.starts_with(b))) {
            self.look_in_bin();
        }
        let mut unknown = Vec::new();
        let Some((new_dirs, moved)) = self.change_tree(|tree| {
            let (mut dirs, mut files, mut moved) = (Vec::new(), Vec::new(), 0);
            for (dir, listing) in &updates {
                match tree.lookup(dir).filter(|&d| tree.node(d).is_dir() && !tree.node(d).has(LINK)) {
                    Some(id) => {
                        let a = tree.apply_listing(id, listing);
                        // Ids only hold until the next listing is applied.
                        dirs.extend(a.new_dirs.iter().map(|&d| tree.path(d)));
                        files.extend(a.new_files.iter().map(|&f| tree.path(f)));
                        moved += a.moved;
                    }
                    None => unknown.push(dir.clone()),
                }
            }
            let files: Vec<NodeId> = files.iter().filter_map(|f| tree.lookup(f)).collect();
            tree.resolve_links(&files);
            (dirs, moved)
        }) else {
            return;
        };
        // The folder may be part of one that is still being scanned; look again a few times.
        for dir in unknown {
            let tries = self.retries.entry(dir.clone()).or_default();
            *tries += 1;
            if *tries <= 5
                && let Some(w) = &self.watcher
            {
                w.retry(&dir);
            }
        }
        if self.retries.len() > 10_000 {
            self.retries.clear();
        }
        if !new_dirs.is_empty() {
            let generation = self.tree_generation;
            self.spawn(move || Event::Arrived {
                generation,
                folders: new_dirs
                    .into_iter()
                    .filter_map(|d| Some((d.clone(), scan_with(&d, &Progress::default(), 2).ok()??)))
                    .collect(),
            });
        }
        self.after_live(moved);
    }

    fn after_live(&mut self, moved: u64) {
        let quiet = self.dialog.is_none() && self.zooming.is_none();
        if quiet && self.last_recount.elapsed() > Duration::from_secs(60) && self.tree.as_ref().is_some_and(|t| t.needs_full) {
            self.change_tree(Tree::finalize);
            self.last_recount = Instant::now();
            self.revision += 1;
        }
        let Some(tree) = &self.tree else { return };
        let free = |v: &Option<Space>| v.map_or(0, |s| s.free);
        let before = free(&self.volume);
        if self.volume.is_some() {
            self.volume = sys::space(&tree.base).or(self.volume);
        }
        self.drift += moved + before.abs_diff(free(&self.volume));
        // Redraw only for changes big enough to see, so blocks don't twitch under the pointer.
        let stale = self.view.as_ref().is_some_and(|v| {
            v.tiles.iter().any(|t| matches!(t.item, Item::Node(id) if !tree.is_live(id)))
        });
        if stale || self.drift > (tree.node(self.zoom).size / 500).max(1) {
            self.revision += 1;
        }
    }

    /// Find out what the Recycle Bin holds, which can take a while.
    fn look_in_bin(&self) {
        let root = self.bin_root.clone();
        self.spawn(move || Event::Bin { bin: sys::bin(&root), root });
    }

    /// Recompute everything derived from the tree. Runs whenever the picture is rebuilt.
    fn refresh_derived(&mut self) {
        self.drift = 0;
        if let Some(tree) = &self.tree {
            self.found = search(tree, &self.query);
            if let Some(g) = &mut self.growth {
                g.refresh(tree);
            }
            if let Some(d) = &mut self.dupes {
                d.refresh(tree);
            }
        }
    }

    fn cancel_scan(&mut self) {
        if let Some(s) = self.scanning.take() {
            s.progress.cancel.store(true, Relaxed);
        }
    }

    fn refresh_volume(&mut self) {
        let Some(tree) = &self.tree else { return };
        self.volume = sys::is_volume_root(&tree.base).then(|| sys::space(&tree.base)).flatten();
        self.denied = tree.denied_count();
        let root = sys::volume_root(&tree.base);
        if root != self.bin_root {
            self.bin = Bin::default();
            self.bin_root = root;
        }
        self.look_in_bin();
        self.revision += 1;
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Drives(d) => self.drives = Some(d),
            Event::Picked(path) => {
                self.busy = None;
                if let Some(p) = path {
                    self.start_scan(p);
                }
            }
            Event::Scanned { generation, result, earlier } => {
                if generation != self.generation {
                    return;
                }
                let Some(scanning) = self.scanning.take() else { return };
                let took = scanning.started.elapsed().as_secs_f32();
                match result {
                    Ok(Some(tree)) => {
                        self.status = format!("{} files scanned in {took:.1} s", count(tree.node(ROOT).files as u64));
                        let same = self.tree.as_ref().is_some_and(|t| history::same_base(&t.base, &tree.base));
                        self.tree = Some(tree);
                        self.tree_generation = generation;
                        self.watcher = scanning.watcher;
                        if let Some(w) = &self.watcher {
                            w.ready();
                        }
                        self.watch_failed = false;
                        self.missed = false;
                        self.last_recount = Instant::now();
                        self.retries.clear();
                        self.earlier = earlier;
                        self.growth = None;
                        if self.panel == Some(Panel::Growth) {
                            self.load_growth(0);
                        }
                        if !same {
                            self.stop_duplicates();
                            self.dupes = None;
                            self.query.clear();
                        }
                        self.zoom = ROOT;
                        self.selection.clear();
                        self.refresh_volume();
                    }
                    Ok(None) => {}
                    Err(e) => self.dialog = Some(Dialog::Error(e)),
                }
            }
            Event::Changed(c) => {
                self.busy = None;
                if c.generation == self.tree_generation {
                    self.change_tree(|tree| {
                        for id in c.gone.iter().filter_map(|p| tree.lookup(p)).collect::<Vec<_>>() {
                            tree.remove(id);
                        }
                        for (path, sub) in c.rescanned {
                            if let Some(id) = tree.lookup(&path) {
                                let files = tree.graft(id, sub);
                                tree.resolve_links(&files);
                            }
                        }
                        if tree.needs_full {
                            tree.finalize();
                        }
                    });
                    self.refresh_volume();
                }
                self.last_cleanup = Some(c.message.clone());
                self.status = c.message;
                if let Some(e) = c.error {
                    self.dialog = Some(Dialog::Error(e));
                }
            }
            Event::Live { generation, signal } => {
                if generation == self.tree_generation {
                    self.live(signal);
                } else if let (Signal::Unavailable, Some(s)) = (signal, &mut self.scanning) {
                    s.watcher = None;
                }
            }
            Event::Arrived { generation, folders } => {
                if generation == self.tree_generation {
                    let moved = self.change_tree(|tree| {
                        let mut moved = 0;
                        for (path, sub) in folders {
                            if let Some(id) = tree.lookup(&path).filter(|&i| tree.node(i).is_dir()) {
                                moved += sub.node(ROOT).size.abs_diff(tree.node(id).size);
                                let files = tree.graft(id, sub);
                                tree.resolve_links(&files);
                            }
                        }
                        moved
                    });
                    self.after_live(moved.unwrap_or(0));
                }
            }
            Event::Bin { root, bin } if root == self.bin_root => self.bin = bin,
            Event::Bin { .. } => {}
            Event::Duplicate { run, group } => {
                if run == self.dupes_run
                    && let (Some(d), Some(tree)) = (&mut self.dupes, &self.tree)
                {
                    d.add(group);
                    d.refresh(tree);
                }
            }
            Event::DuplicatesDone { run } => {
                if run == self.dupes_run
                    && let Some(d) = &mut self.dupes
                {
                    d.running = false;
                }
            }
            Event::Asked(request) => {
                let answer = self.answer(&request.tool, &request.args);
                let _ = request.reply.send(answer);
            }
        }
    }

    // ---- Actions -----------------------------------------------------------

    fn single(&self) -> Option<NodeId> {
        match self.selection[..] {
            [id] => Some(id),
            _ => None,
        }
    }

    fn zoom_target(&self) -> Option<NodeId> {
        let tree = self.tree.as_ref()?;
        let id = self.single()?;
        let n = tree.node(id);
        let folder = if n.is_dir() { id } else { n.parent };
        (folder != self.zoom && tree.node(folder).size > 0).then_some(folder)
    }

    fn zoom_to(&mut self, id: NodeId) {
        self.zoom = id;
        self.selection.clear();
    }

    fn zoom_out(&mut self) {
        if let Some(tree) = &self.tree
            && self.zoom != ROOT
        {
            let from = self.zoom;
            self.zoom = tree.node(from).parent;
            self.selection = vec![from];
        }
    }

    fn selected_path(&self) -> Option<PathBuf> {
        Some(self.tree.as_ref()?.path(self.single()?))
    }

    fn with_path(&mut self, action: impl FnOnce(&Path) -> Result<(), String>) {
        if let Some(p) = self.selected_path()
            && let Err(e) = action(&p)
        {
            self.dialog = Some(Dialog::Error(format!("{}\n\n{e}", p.display())));
        }
    }

    fn can_delete(&self) -> bool {
        self.settings.allow_delete && self.busy.is_none() && self.scanning.is_none() && !self.selection.is_empty()
    }

    /// Select an item, moving the view only if it can't be seen from here.
    fn show(&mut self, id: NodeId) {
        let Some(tree) = self.tree.as_ref().filter(|t| t.is_live(id)) else { return };
        let visible = self
            .view
            .as_ref()
            .is_some_and(|v| v.key.zoom == self.zoom && v.tiles.iter().any(|t| t.item == Item::Node(id)));
        if !visible && id != ROOT {
            self.zoom = tree.node(id).parent;
        }
        self.selection = vec![id];
    }

    fn plan_delete(&mut self, reason: Option<String>) {
        let Some(tree) = &self.tree else { return };
        if !self.can_delete() {
            return;
        }
        // Drop items already covered by a selected parent folder.
        let ids: Vec<NodeId> = self
            .selection
            .iter()
            .copied()
            .filter(|&i| !self.selection.iter().any(|&o| o != i && tree.is_within(i, o)))
            .collect();
        let policy = sys::bin_policy(&self.bin_root);
        let mut blocked = (policy == BinPolicy::Unavailable).then(|| {
            "This drive has no active Recycle Bin, so deleting here would be permanent. \
             Use File Explorer if you are sure."
                .to_owned()
        });
        let hard_linked = ids.iter().map(|&i| tree.hard_linked_bytes(i)).sum();
        let mut items = Vec::new();
        for id in ids {
            let n = tree.node(id);
            let path = tree.path(id);
            // Elsewhere than on Windows, a folder can also be a whole drive.
            if cfg!(unix) && (n.is_dir() && n.has(LINK) || sys::is_volume_root(&path)) {
                blocked.get_or_insert(format!("{}\n\nThis is another drive, which can't be deleted.", path.display()));
            }
            let note = match self.rules.check(&path, n.attributes & 4 != 0) {
                Verdict::Allow => None,
                Verdict::Warn(w) => Some(w),
                Verdict::Block(why) => {
                    blocked.get_or_insert(format!("{}\n\n{why}", path.display()));
                    None
                }
            };
            items.push(PlanItem { path, size: n.size, files: n.files, note });
        }
        items.sort_by_key(|i| std::cmp::Reverse(i.size));
        let largest = items.first().map_or(0, |i| i.size);
        let over_limit = match policy {
            BinPolicy::Limit(Some(limit)) if largest > limit => Some(limit),
            _ => None,
        };
        let covered = |p: &Path| items.iter().any(|i| p.starts_with(&i.path));
        let last_copies = self.dupes.as_ref().map_or(0, |d| {
            d.groups.iter().filter(|g| g.files.iter().all(|f| covered(&f.path))).count()
        });
        self.dialog = Some(Dialog::Delete(DeletePlan {
            total: items.iter().map(|i| i.size).sum(),
            hard_linked,
            reason,
            last_copies,
            opened: Instant::now(),
            over_limit,
            blocked,
            items,
        }));
    }

    /// The bin's own folders in the picture, so their blocks grow or shrink after an action.
    fn bin_nodes(&self) -> Vec<PathBuf> {
        let Some(tree) = &self.tree else { return Vec::new() };
        let dirs = sys::bin_dirs(&self.bin_root);
        dirs.iter().filter_map(|d| Some(tree.path(tree.lookup(d)?))).collect()
    }

    fn delete(&mut self, plan: DeletePlan) {
        let (generation, hwnd, root, bin_nodes) = (self.tree_generation, self.hwnd, self.bin_root.clone(), self.bin_nodes());
        self.busy = Some("Deleting…");
        self.spawn(move || {
            let paths: Vec<PathBuf> = plan.items.iter().map(|i| i.path.clone()).collect();
            let before = if sys::BIN_KEEPS_ALL { Bin::default() } else { sys::bin(&root) };
            let error = sys::recycle(&paths, hwnd).err();
            let after = if sys::BIN_KEEPS_ALL { Bin::default() } else { sys::bin(&root) };
            let mut c = Changes { generation, error, ..Default::default() };
            let mut removed = 0;
            for item in &plan.items {
                // Believe the disk, not the request: items can be skipped or partly removed.
                match std::fs::symlink_metadata(sys::long(&item.path)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        c.gone.push(item.path.clone());
                        removed += item.size;
                    }
                    Ok(m) if m.is_dir() => rescan(&mut c, &item.path),
                    _ => {}
                }
            }
            for path in &bin_nodes {
                rescan(&mut c, path);
            }
            let n = c.gone.len();
            c.message = if n == 0 {
                "Nothing was deleted.".into()
            } else if sys::BIN_KEEPS_ALL || after.items >= before.items + n as u64 {
                format!("Moved {} to the {BIN}. Empty it to free the space.", bytes(removed))
            } else {
                format!("Deleted {}. Windows did not keep all of it in the Recycle Bin.", bytes(removed))
            };
            Event::Changed(c)
        });
    }

    fn empty_bin(&mut self) {
        let (generation, hwnd, root, bin_nodes) = (self.tree_generation, self.hwnd, self.bin_root.clone(), self.bin_nodes());
        self.busy = Some("Emptying…");
        self.spawn(move || {
            let before = sys::space(&root).map_or(0, |s| s.free);
            let error = sys::empty_bin(&root, hwnd).err();
            let freed = sys::space(&root).map_or(0, |s| s.free).saturating_sub(before);
            let mut c = Changes { generation, error, message: format!("{} freed.", bytes(freed)), ..Default::default() };
            for path in &bin_nodes {
                rescan(&mut c, path);
            }
            Event::Changed(c)
        });
    }

    fn rescan_folder(&mut self, id: NodeId) {
        let Some(tree) = &self.tree else { return };
        let (generation, path) = (self.tree_generation, tree.path(id));
        self.busy = Some("Rescanning folder…");
        self.spawn(move || {
            let mut c = Changes { generation, message: format!("Rescanned {}", path.display()), ..Default::default() };
            rescan(&mut c, &path);
            Event::Changed(c)
        });
    }

    /// Get to see what is hidden from this user.
    fn unlock(&mut self) {
        let Some(tree) = &self.tree else { return };
        match sys::unlock(&tree.base) {
            Ok(true) => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Ok(false) => {}
            Err(e) => self.dialog = Some(Dialog::Error(e)),
        }
    }

    // ---- Toolbar and status bar --------------------------------------------

    fn toolbar(&mut self, ui: &mut Ui) {
        let idle = self.busy.is_none();
        let ready = self.tree.is_some() && self.scanning.is_none() && idle;
        let button = |ui: &mut Ui, on: bool, text: &str, tip: &str| {
            ui.add_enabled(on, Button::new(text)).on_hover_text(tip).clicked()
        };
        ui.horizontal_wrapped(|ui| {
            if button(ui, idle, "Open…", &format!("Choose a drive or folder ({}+O)", sys::COMMAND_KEY)) {
                self.show_open();
            }
            if button(ui, ready, "Reload", "Scan again (F5)") {
                self.reload();
            }
            ui.separator();
            if button(ui, ready && self.zoom != ROOT, "Zoom Full", "Show everything (Home)") {
                self.zoom_to(ROOT);
            }
            if button(ui, ready && self.zoom_target().is_some(), "Zoom In", "Look inside the selected folder (Enter or double-click)")
                && let Some(t) = self.zoom_target()
            {
                self.zoom_to(t);
            }
            if button(ui, ready && self.zoom != ROOT, "Zoom Out", "Up one folder (Backspace)") {
                self.zoom_out();
            }
            if self.volume.is_some() {
                ui.toggle_value(&mut self.settings.show_free, "Free Space").on_hover_text("Include free space in the picture");
            }
            ui.separator();
            if button(ui, ready && self.single().is_some(), "Run or Open", "Open with the default program") {
                self.with_path(sys::open);
            }
            if button(ui, ready && self.can_delete(), "Delete", &format!("Move the selection to the {BIN} ({})", sys::DELETE_KEY)) {
                self.plan_delete(None);
            }
            let bin = if self.bin.items > 0 { format!("{} ({})", sys::EMPTY_BIN, bytes(self.bin.bytes)) } else { sys::EMPTY_BIN.into() };
            if button(ui, ready && self.settings.allow_delete && self.bin.items > 0, &bin, &format!("Permanently remove what is in this drive's {BIN}")) {
                self.dialog = Some(Dialog::EmptyBin);
            }
            ui.separator();
            if ui.add_enabled(ready, Button::selectable(self.panel == Some(Panel::Growth), "What Grew")).on_hover_text("Compare with an earlier scan").clicked() {
                self.toggle_panel(Panel::Growth);
            }
            if ui.add_enabled(ready, Button::selectable(self.panel == Some(Panel::Duplicates), "Duplicates")).on_hover_text("Find files with identical contents").clicked() {
                self.toggle_panel(Panel::Duplicates);
            }
            ui.separator();
            if ui.button("Setup…").clicked() {
                self.dialog = Some(Dialog::Setup);
            }
            if ui.button("About").clicked() {
                self.dialog = Some(Dialog::About);
            }
            ui.separator();
            ui.add_enabled_ui(ready, |ui| self.search_box(ui));
        });
    }

    fn reload(&mut self) {
        if let Some(p) = self.tree.as_ref().map(|t| t.base.clone()) {
            self.start_scan(p);
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(s) = self.volume {
                    ui.label(format!("{} free of {}", bytes(s.free), bytes(s.total)));
                    ui.separator();
                }
                if self.clients.load(Relaxed) > 0 && self.settings.assistants {
                    ui.label("Assistant connected").on_hover_text("An AI assistant can query and steer this window. Turn this off in Setup.");
                    ui.separator();
                }
                if self.missed && self.scanning.is_none() {
                    if ui.link("Slightly out of date").on_hover_text("Too many files changed at once to follow. Click to scan again.").clicked() {
                        self.reload();
                    }
                    ui.separator();
                } else if self.watcher.is_some() && self.scanning.is_none() {
                    ui.weak("Live").on_hover_text("The picture follows changes on disk");
                    ui.separator();
                }
                if self.denied > 0 && self.scanning.is_none() {
                    let text = format!("{} folders unreadable", count(self.denied as u64));
                    match sys::UNLOCK_HINT {
                        Some(hint) if !self.admin => {
                            if ui.link(text).on_hover_text(hint).clicked() {
                                self.unlock();
                            }
                        }
                        _ => drop(ui.label(text)),
                    }
                    ui.separator();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let text = match (&self.tree, &self.selection[..]) {
                        _ if self.busy.is_some() => {
                            ui.spinner();
                            self.busy.unwrap().to_owned()
                        }
                        (Some(t), &[id]) => format!("{}   {}", bytes(t.node(id).size), t.path(id).display()),
                        (Some(t), many @ [_, ..]) => {
                            let total = many
                                .iter()
                                .filter(|&&i| !many.iter().any(|&o| o != i && t.is_within(i, o)))
                                .map(|&i| t.node(i).size)
                                .sum();
                            format!("{} items selected, {}", many.len(), bytes(total))
                        }
                        _ => match &self.found {
                            Some(f) => format!("{} matches, {}", count(f.count as u64), bytes(f.bytes)),
                            None => self.status.clone(),
                        },
                    };
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        });
    }

    /// Where we are: every folder above the current view is a link.
    fn breadcrumbs(&mut self, ui: &mut Ui) {
        let Some(tree) = &self.tree else { return };
        let mut chain = vec![self.zoom];
        while *chain.last().unwrap() != ROOT {
            chain.push(tree.node(*chain.last().unwrap()).parent);
        }
        let mut go = None;
        ui.horizontal_wrapped(|ui| {
            for (i, &id) in chain.iter().rev().enumerate() {
                if i > 0 {
                    ui.weak("›");
                }
                if id == self.zoom {
                    ui.strong(tree.name(id));
                } else if ui.link(tree.name(id)).clicked() {
                    go = Some(id);
                }
            }
            let n = tree.node(self.zoom);
            ui.weak(format!("{} in {} files", bytes(n.size), count(n.files as u64)));
            if self.panel == Some(Panel::Growth) && self.growth.is_some() {
                swatches(ui, &panels::GROWTH_LEGEND);
            } else {
                legend(ui, self.settings.coloring);
            }
        });
        if let Some(id) = go {
            self.zoom_to(id);
        }
    }

    // ---- Treemap -----------------------------------------------------------

    fn build_view(&self, key: ViewKey) -> Option<View> {
        let tree = self.tree.as_ref()?;
        let mut items = layout::children(tree, key.zoom);
        if key.zoom == ROOT
            && let Some(space) = self.volume
        {
            let unseen = (space.total - space.free).saturating_sub(tree.node(ROOT).size);
            items.push((Item::Unseen(unseen), unseen));
            if key.settings.show_free {
                items.push((Item::Free(space.free), space.free));
            }
            items.retain(|i| i.1 > 0);
            items.sort_by_key(|i| std::cmp::Reverse(i.1));
        }
        let opt = Options { min_side: key.settings.detail, title_height: 16.0, pixels_per_point: key.scale };
        let tiles = layout::layout(tree, &items, key.rect, &opt);
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);

        let mut mesh = Mesh::default();
        let mut labels = Vec::new();
        let px = 1.0 / key.scale;
        for t in &tiles {
            let mut fill = tile_color(tree, t, key.settings.coloring, now);
            if let (Item::Node(id), Some(Panel::Growth), Some(g)) = (t.item, self.panel, &self.growth) {
                fill = g.color(tree, id);
            }
            if let Some(f) = &self.found {
                let (lit, near) = match t.item {
                    Item::Node(id) => (f.covers(tree, id), f.state(id) == CONTAINS),
                    _ => (false, false),
                };
                if !lit {
                    fill = mix(fill, Color32::from_gray(120), if near { 0.5 } else { 0.85 });
                }
            }
            bevel(&mut mesh, t.rect, fill, px);
            tile_labels(tree, t, key.settings.show_sizes, &mut labels);
        }
        Some(View { key, tiles, mesh: Arc::new(mesh), labels })
    }

    /// Animate from the previous picture if only the zoomed folder changed.
    fn start_zoom(&self, from: View, start: f64) -> Option<Zoom> {
        let (to, tree) = (self.view.as_ref()?, self.tree.as_ref()?);
        let only_zoom_changed = ViewKey { zoom: to.key.zoom, ..from.key.clone() } == to.key;
        if !(only_zoom_changed && self.settings.animate && self.system_animations) {
            return None;
        }
        let inward = tree.is_within(to.key.zoom, from.key.zoom);
        let (outer, inner) = if inward { (&from, to) } else { (to, &from) };
        if !tree.is_within(inner.key.zoom, outer.key.zoom) {
            return None;
        }
        // The folder may be too small to have a block of its own; then use the nearest one around it.
        let mut id = inner.key.zoom;
        let tile = loop {
            if let Some(t) = outer.tiles.iter().find(|t| t.item == Item::Node(id)) {
                break t;
            }
            if id == outer.key.zoom || id == ROOT {
                return None;
            }
            id = tree.node(id).parent;
        };
        let slot = Rect::from_min_max(pos2(tile.rect.min.x, tile.rect.min.y + tile.title), tile.rect.max);
        Some(Zoom { from, slot, inward, start })
    }

    fn draw_zoom(&self, painter: &egui::Painter, full: Rect, progress: f32) {
        let (Some(zoom), Some(to)) = (&self.zooming, &self.view) else { return };
        let (outer, inner) = if zoom.inward { (&zoom.from, to) } else { (to, &zoom.from) };
        let eased = progress * progress * (3.0 - 2.0 * progress);
        // 0: outer picture at rest, 1: inner folder fills the window.
        let depth = if zoom.inward { eased } else { 1.0 - eased };
        let window = zoom.slot.lerp_towards(&full, depth);
        painter.rect_filled(full, 0.0, Color32::from_gray(150));
        draw_moved(painter, outer, zoom.slot, window, 1.0, (1.0 - depth * 2.5).max(0.0));
        let inside = painter.with_clip_rect(window);
        draw_moved(&inside, inner, full, window, (depth * 1.8).min(1.0), ((depth - 0.6) * 2.5).max(0.0));
    }

    fn treemap(&mut self, ui: &mut Ui) {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        let key = ViewKey {
            rect,
            scale: ui.ctx().pixels_per_point(),
            zoom: self.zoom,
            revision: self.revision,
            settings: self.settings.clone(),
        };
        if self.view.as_ref().is_none_or(|v| v.key != key) {
            let from = self.view.take();
            if from.as_ref().is_none_or(|v| v.key.revision != key.revision) {
                self.refresh_derived();
            }
            self.view = self.build_view(key);
            self.zooming = from.and_then(|from| self.start_zoom(from, ui.input(|i| i.time)));
        }
        if let Some(progress) = self.zooming.as_ref().map(|z| (ui.input(|i| i.time) - z.start) / ZOOM_SECONDS) {
            if progress < 1.0 {
                // Clicks are ignored while blocks are moving, so nothing is selected by accident.
                self.draw_zoom(&ui.painter_at(rect), rect, progress as f32);
                ui.ctx().request_repaint();
                return;
            }
            self.zooming = None;
        }
        let (Some(view), Some(tree)) = (&self.view, &self.tree) else { return };

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, Color32::from_gray(150));
        painter.add(Shape::mesh(view.mesh.clone()));
        for l in &view.labels {
            let mut job = LayoutJob::simple_singleline(l.text.clone(), FontId::proportional(l.size), Color32::BLACK);
            job.wrap = egui::text::TextWrapping::truncate_at_width(l.rect.width());
            let galley = painter.layout_job(job);
            let pos = if l.centered {
                Align2::CENTER_CENTER.anchor_size(l.rect.center(), galley.size()).min
            } else {
                l.rect.min
            };
            painter.galley(pos, galley, Color32::BLACK);
        }
        if view.tiles.is_empty() {
            painter.text(rect.center(), Align2::CENTER_CENTER, "This folder is empty.", FontId::proportional(16.0), Color32::BLACK);
        }

        // Selection, then the folders under the pointer.
        for t in &view.tiles {
            if let Item::Node(id) = t.item
                && self.selection.contains(&id)
            {
                painter.rect_filled(t.rect, 0.0, Color32::from_rgba_unmultiplied(20, 60, 200, 60));
                painter.rect_stroke(t.rect, 0.0, Stroke::new(2.5, Color32::from_rgb(15, 40, 170)), StrokeKind::Inside);
            }
        }
        let hit = response.hover_pos().and_then(|p| layout::hit(&view.tiles, p));
        if let Some(i) = hit {
            let p = response.hover_pos().unwrap();
            for t in view.tiles[..i].iter().filter(|t| t.open && t.rect.contains(p)) {
                painter.rect_stroke(t.rect, 0.0, Stroke::new(1.0, Color32::from_black_alpha(150)), StrokeKind::Inside);
            }
            painter.rect_stroke(view.tiles[i].rect, 0.0, Stroke::new(2.0, Color32::BLACK), StrokeKind::Inside);
        }

        // A click counts where it landed, even if the pointer has already left the window.
        let hit = response.interact_pointer_pos().map_or(hit, |p| layout::hit(&view.tiles, p));
        let hit_item = hit.map(|i| view.tiles[i].item);
        let hit_node = match hit_item {
            Some(Item::Node(id)) => Some(id),
            _ => None,
        };
        let is_dir = hit_node.is_some_and(|id| tree.node(id).is_dir());

        let mut run = false;
        let mut zoom = None;
        // Selecting a block and then double-clicking it quickly arrives as a triple click.
        let opens = response.double_clicked() || response.triple_clicked() && !self.click_opened;
        if response.clicked() {
            self.click_opened = opens;
        }
        if opens {
            if is_dir {
                zoom = hit_node.filter(|&id| tree.node(id).size > 0);
            } else {
                run = hit_node.is_some();
            }
        } else if response.clicked() {
            let extend = ui.input(|i| i.modifiers.command);
            match hit_node {
                Some(id) if extend => match self.selection.iter().position(|&s| s == id) {
                    Some(at) => {
                        self.selection.remove(at);
                    }
                    None => self.selection.push(id),
                },
                Some(id) => self.selection = vec![id],
                None if !extend => self.selection.clear(),
                None => {}
            }
        } else if response.secondary_clicked()
            && let Some(id) = hit_node
            && !self.selection.contains(&id)
        {
            self.selection = vec![id];
        }

        let menu_open = response.context_menu_opened();
        if self.settings.tooltips
            && !menu_open
            && let Some(item) = hit_item
        {
            let growth = self.growth.as_ref().filter(|_| self.panel == Some(Panel::Growth));
            response.clone().on_hover_ui_at_pointer(|ui| {
                tooltip(ui, tree, item);
                if let (Some(g), Item::Node(id)) = (growth, item) {
                    ui.label(g.describe(tree, id));
                }
            });
        }
        if !self.selection.is_empty() {
            response.context_menu(|ui| self.context_menu(ui));
        }
        if run {
            self.with_path(sys::open);
        }
        if let Some(id) = zoom {
            self.zoom_to(id);
        }
    }

    fn context_menu(&mut self, ui: &mut Ui) {
        let single = self.single();
        let is_dir = single.is_some_and(|id| self.tree.as_ref().is_some_and(|t| t.node(id).is_dir()));
        let idle = self.busy.is_none();
        let item = |ui: &mut Ui, on: bool, text: &str| ui.add_enabled(on, Button::new(text)).clicked();
        if item(ui, self.zoom_target().is_some(), "Zoom In")
            && let Some(t) = self.zoom_target()
        {
            self.zoom_to(t);
        }
        if item(ui, self.zoom != ROOT, "Zoom Out") {
            self.zoom_out();
        }
        ui.separator();
        if item(ui, single.is_some(), "Run or Open") {
            self.with_path(sys::open);
        }
        if item(ui, single.is_some(), &format!("Show in {}", sys::FILE_MANAGER)) {
            self.with_path(sys::reveal);
        }
        if item(ui, single.is_some(), "Copy Path")
            && let Some(p) = self.selected_path()
        {
            ui.ctx().copy_text(p.display().to_string());
        }
        if item(ui, single.is_some(), sys::PROPERTIES) {
            self.with_path(sys::properties);
        }
        if is_dir && item(ui, idle, "Rescan This Folder") {
            self.rescan_folder(single.unwrap());
        }
        ui.separator();
        if item(ui, self.can_delete(), "Delete…") {
            self.plan_delete(None);
        }
    }

    fn keys(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.scanning.is_some() || self.busy.is_some() || ctx.any_popup_open() {
            return;
        }
        let pressed = |k| ctx.input(|i| i.key_pressed(k));
        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
            self.focus_search = true;
        } else if ctx.egui_wants_keyboard_input() {
            // Typing in the search box: Delete and Backspace edit the text, not the disk.
        } else if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::O)) {
            self.show_open();
        } else if cfg!(target_os = "macos") && ctx.input(|i| i.modifiers.command && i.key_pressed(Key::Backspace)) {
            self.plan_delete(None);
        } else if pressed(Key::F5) || ctx.input(|i| i.modifiers.command && i.key_pressed(Key::R)) {
            self.reload();
        } else if pressed(Key::Delete) {
            self.plan_delete(None);
        } else if pressed(Key::Backspace) {
            self.zoom_out();
        } else if pressed(Key::Home) {
            self.zoom_to(ROOT);
        } else if pressed(Key::Escape) {
            if self.selection.is_empty() {
                self.query.clear();
                self.revision += 1;
            }
            self.selection.clear();
        } else if pressed(Key::Enter)
            && ctx.memory(|m| m.focused().is_none())
            && let Some(t) = self.zoom_target()
        {
            self.zoom_to(t);
        }
    }

    // ---- Dialogs -----------------------------------------------------------

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else { return };
        enum After {
            Keep,
            Close,
            Scan(PathBuf),
            Pick,
            Delete,
            EmptyBin,
        }
        let mut after = After::Keep;
        let response = egui::Modal::new(egui::Id::new("dialog")).show(ctx, |ui| match &mut dialog {
            Dialog::Open => {
                ui.set_width(420.0);
                ui.heading("Which drive or folder?");
                ui.add_space(6.0);
                match &self.drives {
                    None => {
                        ui.spinner();
                    }
                    Some(drives) => {
                        for d in drives {
                            if drive_button(ui, d) {
                                after = After::Scan(d.root.clone());
                            }
                        }
                    }
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Choose a folder…").clicked() {
                        after = After::Pick;
                    }
                    if ui.button("Cancel").clicked() {
                        after = After::Close;
                    }
                });
            }
            Dialog::Setup => {
                ui.set_width(380.0);
                ui.heading("Setup");
                ui.add_space(6.0);
                let s = &mut self.settings;
                ui.label("Color blocks by");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut s.coloring, Coloring::Depth, "Folder depth");
                    ui.selectable_value(&mut s.coloring, Coloring::Type, "File type");
                    ui.selectable_value(&mut s.coloring, Coloring::Age, "Last change");
                });
                ui.add_space(8.0);
                ui.add(egui::Slider::new(&mut s.detail, 3.0..=20.0).step_by(1.0).text("Smallest block"))
                    .on_hover_text("Lower values show more, smaller files");
                ui.add_space(4.0);
                ui.checkbox(&mut s.show_sizes, "Show sizes on blocks");
                ui.checkbox(&mut s.show_free, "Show free space");
                ui.checkbox(&mut s.tooltips, "Show details when pointing at a block");
                ui.checkbox(&mut s.animate, "Animate zooming");
                ui.checkbox(&mut s.live, "Keep the picture up to date as files change");
                ui.checkbox(&mut s.allow_delete, "Allow deleting");
                ui.add_space(8.0);
                ui.checkbox(&mut s.assistants, "Let AI assistants on this computer connect")
                    .on_hover_text("They can see names and sizes and steer this window. They can suggest deleting, but only you can confirm.");
                ui.add_enabled_ui(s.assistants, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Copy setup command for");
                        for (client, name) in [("claude", "Claude Code"), ("codex", "Codex")] {
                            if ui.button(name).on_hover_text(mcp::setup_command(client)).clicked() {
                                ui.ctx().copy_text(mcp::setup_command(client));
                            }
                        }
                    });
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Done").clicked() {
                        after = After::Close;
                    }
                    if ui.button("Restore defaults").clicked() {
                        *s = Settings::default();
                    }
                });
            }
            Dialog::About => {
                ui.set_width(380.0);
                ui.heading(concat!("DiskQuilt ", env!("CARGO_PKG_VERSION")));
                ui.add_space(4.0);
                ui.label(
                    "Shows what is filling your disk as a map of nested blocks, and helps you clean it up.",
                );
                ui.add_space(8.0);
                if ui.button("Close").clicked() {
                    after = After::Close;
                }
            }
            Dialog::Error(text) => {
                ui.set_width(420.0);
                ui.heading("That didn't work");
                ui.add_space(4.0);
                ui.label(text.as_str());
                ui.add_space(8.0);
                if ui.button("Close").clicked() {
                    after = After::Close;
                }
            }
            Dialog::EmptyBin => {
                ui.set_width(420.0);
                ui.heading(format!("{}?", sys::EMPTY_BIN));
                ui.add_space(4.0);
                ui.label(format!(
                    "{} items ({}) in the {BIN} on {} will be permanently deleted, \
                     including anything you deleted outside this program. This can't be undone.",
                    count(self.bin.items),
                    bytes(self.bin.bytes),
                    self.bin_root.display()
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        after = After::Close;
                    }
                    if ui.add(danger("Delete permanently")).clicked() {
                        after = After::EmptyBin;
                    }
                });
            }
            Dialog::Delete(plan) => {
                ui.set_width(520.0);
                match delete_dialog(ui, plan) {
                    Some(true) => after = After::Delete,
                    Some(false) => after = After::Close,
                    None => {}
                }
            }
        });
        if matches!(after, After::Keep) && response.should_close() {
            after = After::Close;
        }
        if let (After::Close, Dialog::Delete(p)) = (&after, &dialog)
            && p.reason.is_some()
        {
            self.last_cleanup = Some("The user declined the suggestion.".into());
        }
        match (after, dialog) {
            (After::Keep, d) => self.dialog = Some(d),
            (After::Close, _) => {}
            (After::Scan(p), _) => self.start_scan(p),
            (After::Pick, _) => {
                let hwnd = self.hwnd;
                self.busy = Some("Choosing a folder…");
                self.spawn(move || Event::Picked(sys::pick_folder(hwnd)));
            }
            (After::Delete, Dialog::Delete(plan)) => self.delete(plan),
            (After::Delete, _) => {}
            (After::EmptyBin, _) => self.empty_bin(),
        }
    }

    fn scanning_panel(&mut self, ui: &mut Ui) {
        let Some(s) = &self.scanning else { return };
        ui.ctx().request_repaint_after(Duration::from_millis(80));
        let done = s.progress.bytes.load(Relaxed);
        let mut cancel = false;
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.35);
            ui.heading(format!("Scanning {}", s.path.display()));
            ui.add_space(8.0);
            match s.expected {
                Some(total) if total > 0 => {
                    let part = (done as f32 / total as f32).min(1.0);
                    ui.add(ProgressBar::new(part).desired_width(420.0).show_percentage());
                }
                _ => {
                    ui.spinner();
                }
            }
            ui.add_space(6.0);
            ui.label(format!(
                "{} files in {} folders, {}",
                count(s.progress.files.load(Relaxed)),
                count(s.progress.dirs.load(Relaxed)),
                bytes(done)
            ));
            let current = s.progress.current.lock().unwrap().clone();
            ui.add(egui::Label::new(RichText::new(current).weak()).truncate());
            ui.add_space(8.0);
            cancel = ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape));
        });
        if cancel {
            self.cancel_scan();
            self.status = "Scan cancelled".into();
            if self.tree.is_none() {
                self.show_open();
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    /// Also runs while minimized, so assistants still get answers.
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pump();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "settings", &self.settings);
    }
}

impl App {
    /// Handle everything the background threads sent.
    fn pump(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            self.handle(e);
        }
        if !self.settings.live {
            self.watcher = None;
        } else if let (None, false, None, Some(tree)) = (&self.watcher, self.watch_failed, &self.scanning, &self.tree) {
            let w = self.watch(&tree.base, self.tree_generation);
            w.ready();
            self.watcher = Some(w);
        }
    }

    fn draw(&mut self, ui: &mut Ui) {
        self.pump();
        let ctx = ui.ctx().clone();
        self.keys(&ctx);
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(3.0);
            self.toolbar(ui);
            if self.scanning.is_none() {
                self.breadcrumbs(ui);
            }
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.scanning.is_none() && self.tree.is_some() {
            self.side_panel(ui);
        }
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            if self.scanning.is_some() {
                self.scanning_panel(ui);
            } else {
                self.treemap(ui);
            }
        });
        self.dialogs(&ctx);
    }
}

// ---- Helpers ---------------------------------------------------------------

fn rescan(c: &mut Changes, path: &Path) {
    if let Ok(Some(t)) = scan(path, &Progress::default()) {
        c.rescanned.push((path.to_path_buf(), t));
    }
}

fn danger(text: &str) -> Button<'static> {
    Button::new(RichText::new(text.to_owned()).color(Color32::WHITE)).fill(Color32::from_rgb(180, 40, 40))
}

/// `Some(true)` once the user confirms, `Some(false)` if they back out.
fn delete_dialog(ui: &mut Ui, plan: &DeletePlan) -> Option<bool> {
    if let Some(why) = &plan.blocked {
        ui.heading("This can't be deleted here");
        ui.add_space(4.0);
        ui.label(why);
        ui.add_space(8.0);
        return ui.button("Close").clicked().then_some(false);
    }
    let files: u64 = plan.items.iter().map(|i| i.files as u64).sum();
    if let Some(reason) = &plan.reason {
        ui.label(RichText::new("Suggested by your AI assistant:").strong());
        ui.label(RichText::new(format!("“{reason}”")).italics());
        ui.add_space(6.0);
    }
    ui.heading(format!("Move {} to the {BIN}?", bytes(plan.total)));
    ui.weak(format!("{} {}", count(files), if files == 1 { "file" } else { "files" }));
    ui.add_space(4.0);
    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
        for i in &plan.items {
            ui.horizontal_wrapped(|ui| {
                ui.strong(bytes(i.size));
                ui.label(i.path.display().to_string());
            });
            if let Some(note) = &i.note {
                ui.colored_label(ui.visuals().warn_fg_color, note);
            }
        }
    });
    if plan.hard_linked > 0 {
        ui.add_space(4.0);
        ui.label(format!(
            "Up to {} is shared with files elsewhere (hard links) and may not be freed.",
            bytes(plan.hard_linked)
        ));
    }
    if plan.last_copies > 0 {
        ui.add_space(4.0);
        ui.colored_label(
            ui.visuals().error_fg_color,
            format!("This includes every copy in {} sets of duplicates. No copy would be left.", plan.last_copies),
        );
    }
    if let Some(limit) = plan.over_limit {
        ui.add_space(4.0);
        ui.colored_label(
            ui.visuals().error_fg_color,
            format!(
                "Larger than this drive's Recycle Bin ({}). Windows will ask whether to delete it permanently.",
                bytes(limit)
            ),
        );
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let cancel = ui.button("Cancel").clicked();
        // A dialog the user didn't ask for must not catch a click meant for something else.
        let armed = plan.reason.is_none() || plan.opened.elapsed() > Duration::from_secs(1);
        if !armed {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        let confirm = ui.add_enabled(armed, danger(&format!("Move to {BIN}"))).clicked();
        if cancel { Some(false) } else { confirm.then_some(true) }
    })
    .inner
}

fn drive_button(ui: &mut Ui, d: &Drive) -> bool {
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 50.0), Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, d.root.display().to_string()));
    let v = ui.style().interact(&r);
    let p = ui.painter();
    p.rect(rect.shrink(1.0), 4.0, v.weak_bg_fill, v.bg_stroke, StrokeKind::Inside);
    let used = d.space.total - d.space.free;
    let text = v.text_color();
    p.text(
        rect.min + vec2(12.0, 8.0),
        Align2::LEFT_TOP,
        format!("{}  {}", d.root.display(), d.label),
        FontId::proportional(15.0),
        text,
    );
    p.text(
        pos2(rect.max.x - 12.0, rect.min.y + 9.0),
        Align2::RIGHT_TOP,
        format!("{} free of {}", bytes(d.space.free), bytes(d.space.total)),
        FontId::proportional(12.5),
        text,
    );
    let bar = Rect::from_min_max(pos2(rect.min.x + 12.0, rect.max.y - 16.0), pos2(rect.max.x - 12.0, rect.max.y - 9.0));
    p.rect_filled(bar, 3.0, ui.visuals().extreme_bg_color);
    let part = used as f32 / d.space.total as f32;
    let color = if part > 0.95 { Color32::from_rgb(205, 65, 55) } else { Color32::from_rgb(70, 130, 200) };
    p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * part, bar.height())), 3.0, color);
    r.on_hover_text(d.kind).clicked()
}

fn tooltip(ui: &mut Ui, tree: &Tree, item: Item) {
    ui.set_max_width(520.0);
    let id = match item {
        Item::Free(b) => {
            ui.strong("Free space");
            ui.label(bytes(b));
            return;
        }
        Item::Unseen(b) => {
            ui.strong("System and unreadable data");
            ui.label(bytes(b));
            ui.label("In use, but not visible as files: snapshots, file system data and protected folders.");
            return;
        }
        Item::Node(id) => id,
    };
    let n = tree.node(id);
    ui.strong(tree.name(id));
    ui.weak(tree.path(id).display().to_string());
    if n.is_dir() {
        ui.label(format!("{} in {} files", bytes(n.size), count(n.files as u64)));
    } else if n.logical.abs_diff(n.size) > 1 << 20 {
        ui.label(format!("{} on disk ({} file size)", bytes(n.size), bytes(n.logical)));
    } else {
        ui.label(bytes(n.size));
    }
    if let Some((date, time)) = sys::local_time(n.modified) {
        ui.label(format!("Changed {date} {time}"));
    }
    let mut tags = Vec::new();
    for (bit, name) in [(1, "read-only"), (2, "hidden"), (4, "system"), (0x800, "compressed"), (0x4000, "encrypted")] {
        if n.attributes & bit != 0 {
            tags.push(name);
        }
    }
    for (flag, name) in [(LINK, "link"), (HARDLINK, "hard-linked"), (DUPLICATE, "counted elsewhere")] {
        if n.has(flag) {
            tags.push(name);
        }
    }
    if !tags.is_empty() {
        ui.weak(tags.join(", "));
    }
}

fn tile_labels(tree: &Tree, t: &Tile, sizes: bool, out: &mut Vec<Label>) {
    const LINE: f32 = 14.0;
    let (name, size) = match t.item {
        Item::Free(b) => ("Free space".to_owned(), b),
        Item::Unseen(b) => ("System and unreadable".to_owned(), b),
        Item::Node(id) => {
            if t.rect.width() < 26.0 || t.rect.height() < LINE {
                return;
            }
            (tree.name(id), tree.node(id).size)
        }
    };
    if t.rect.width() < 26.0 || t.rect.height() < LINE {
        return;
    }
    if t.open {
        if t.title > 0.0 {
            let text = if sizes && t.rect.width() > 130.0 { format!("{name}  {}", bytes(size)) } else { name };
            let strip = Rect::from_min_size(t.rect.min + vec2(4.0, 1.0), vec2(t.rect.width() - 8.0, t.title - 1.0));
            out.push(Label { rect: strip, text, size: 11.5, centered: false });
        }
        return;
    }
    let mut lines = vec![name];
    if sizes && t.rect.height() >= 2.0 * LINE + 2.0 {
        lines.push(bytes(size));
        if let Item::Node(id) = t.item
            && t.rect.height() >= 3.0 * LINE + 4.0
            && let Some((date, _)) = sys::local_time(tree.node(id).modified)
        {
            lines.push(date);
        }
    }
    let top = t.rect.center().y - lines.len() as f32 * LINE / 2.0;
    for (i, text) in lines.into_iter().enumerate() {
        let min: Pos2 = pos2(t.rect.min.x + 3.0, top + i as f32 * LINE);
        let rect = Rect::from_min_size(min, vec2(t.rect.width() - 6.0, LINE));
        out.push(Label { rect, text, size: 11.5, centered: true });
    }
}

/// Where `p` ends up when everything in `from` is stretched to fill `to`.
fn stretch(p: Pos2, from: Rect, to: Rect) -> Pos2 {
    to.min + (p - from.min) / from.size() * to.size()
}

fn draw_moved(painter: &egui::Painter, view: &View, from: Rect, to: Rect, opacity: f32, text_opacity: f32) {
    let mut mesh = (*view.mesh).clone();
    for v in &mut mesh.vertices {
        v.pos = stretch(v.pos, from, to);
        v.color = v.color.gamma_multiply(opacity);
    }
    painter.add(Shape::mesh(mesh));
    if text_opacity <= 0.0 {
        return;
    }
    let color = Color32::BLACK.gamma_multiply(text_opacity);
    for l in &view.labels {
        let r = Rect::from_min_max(stretch(l.rect.min, from, to), stretch(l.rect.max, from, to));
        if !painter.clip_rect().intersects(r) {
            continue;
        }
        let mut job = LayoutJob::simple_singleline(l.text.clone(), FontId::proportional(l.size), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(l.rect.width());
        let galley = painter.layout_job(job);
        let anchor = if l.centered { r.center() - galley.size() / 2.0 } else { r.min };
        painter.with_clip_rect(r.expand(1.0)).galley(anchor, galley, color);
    }
}

/// A raised block: light top and left edges, dark bottom and right ones.
fn bevel(mesh: &mut Mesh, r: Rect, fill: Color32, px: f32) {
    let shade = |c: Color32, k: f32| {
        let f = |v: u8| (v as f32 * k).min(255.0) as u8;
        Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
    };
    let e = px.max(1.0);
    mesh.add_colored_rect(r, shade(fill, 0.62));
    mesh.add_colored_rect(Rect::from_min_max(r.min, r.max - vec2(e, e)), shade(fill, 1.18));
    mesh.add_colored_rect(r.shrink(e), fill);
}

const DEPTH: [Color32; 8] = [
    Color32::from_rgb(250, 160, 160),
    Color32::from_rgb(250, 205, 140),
    Color32::from_rgb(245, 240, 150),
    Color32::from_rgb(170, 230, 160),
    Color32::from_rgb(150, 228, 225),
    Color32::from_rgb(160, 195, 250),
    Color32::from_rgb(200, 175, 250),
    Color32::from_rgb(245, 175, 230),
];

const TYPES: &[(&str, Color32, &[&str])] = &[
    ("Video", Color32::from_rgb(240, 150, 150), &["mp4", "mkv", "mov", "avi", "webm", "wmv", "m4v", "ts", "mpg"]),
    ("Pictures", Color32::from_rgb(250, 200, 130), &["jpg", "jpeg", "png", "gif", "webp", "tif", "tiff", "bmp", "psd", "raw", "cr2", "cr3", "nef", "arw", "dng", "heic", "exr", "svg"]),
    ("Audio", Color32::from_rgb(240, 235, 140), &["mp3", "wav", "flac", "m4a", "ogg", "aac", "wma", "aiff"]),
    ("Archives and disk images", Color32::from_rgb(200, 170, 240), &["zip", "7z", "rar", "gz", "tar", "xz", "zst", "iso", "cab", "msi", "vhd", "vhdx", "vmdk", "img", "jar", "whl", "pak", "wim"]),
    ("Programs", Color32::from_rgb(150, 195, 245), &["exe", "dll", "sys", "pdb", "lib", "obj", "o", "a", "so", "pyd", "node", "rlib", "rmeta"]),
    ("Documents", Color32::from_rgb(160, 225, 165), &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "epub", "html", "csv", "rtf"]),
    ("Data and models", Color32::from_rgb(140, 220, 220), &["db", "sqlite", "sqlite3", "bin", "dat", "json", "gguf", "safetensors", "ckpt", "pt", "pth", "onnx", "parquet", "lance", "log", "npy", "idx", "pack"]),
];
const OTHER_TYPE: Color32 = Color32::from_rgb(205, 205, 205);

/// Newest to oldest, with the upper age limit in days.
const AGES: [(&str, Color32, i64); 5] = [
    ("Under a month", Color32::from_rgb(150, 220, 150), 30),
    ("Under 6 months", Color32::from_rgb(205, 230, 145), 182),
    ("Under a year", Color32::from_rgb(248, 225, 135), 365),
    ("Under 3 years", Color32::from_rgb(245, 180, 120), 1095),
    ("Older", Color32::from_rgb(228, 130, 125), i64::MAX),
];

fn tile_color(tree: &Tree, t: &Tile, coloring: Coloring, now: i64) -> Color32 {
    let id = match t.item {
        Item::Free(_) => return Color32::from_gray(235),
        Item::Unseen(_) => return Color32::from_gray(178),
        Item::Node(id) => id,
    };
    if coloring == Coloring::Depth {
        return DEPTH[t.depth as usize % DEPTH.len()];
    }
    let n = tree.node(id);
    if n.is_dir() {
        return Color32::from_gray(190);
    }
    if coloring == Coloring::Age {
        let days = (now - (n.modified / 10_000_000 - 11_644_473_600)) / 86_400;
        return AGES.iter().find(|a| days < a.2).unwrap_or(&AGES[4]).1;
    }
    let name = tree.name(id).to_ascii_lowercase();
    let ext = name.rsplit_once('.').map_or("", |x| x.1);
    TYPES.iter().find(|k| k.2.contains(&ext)).map_or(OTHER_TYPE, |k| k.1)
}

fn legend(ui: &mut Ui, coloring: Coloring) {
    let entries: Vec<(&str, Color32)> = match coloring {
        Coloring::Depth => return,
        Coloring::Type => TYPES.iter().map(|k| (k.0, k.1)).chain([("Other", OTHER_TYPE)]).collect(),
        Coloring::Age => AGES.iter().map(|a| (a.0, a.1)).collect(),
    };
    swatches(ui, &entries);
}

fn swatches(ui: &mut Ui, entries: &[(&str, Color32)]) {
    for &(name, color) in entries {
        ui.add_space(4.0);
        let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
        ui.painter().rect_filled(r, 2.0, color);
        ui.small(name);
    }
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

fn bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 999.5 && u < 4 {
        v /= 1024.0;
        u += 1;
    }
    match u {
        0 => format!("{b} bytes"),
        _ if v < 9.995 => format!("{v:.2} {}", UNITS[u]),
        _ if v < 99.95 => format!("{v:.1} {}", UNITS[u]),
        _ => format!("{v:.0} {}", UNITS[u]),
    }
}

fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path as this system shows it.
    fn native(path: &str) -> String {
        path.replace('/', std::path::MAIN_SEPARATOR_STR)
    }

    /// Runs the real interface without a window.
    struct Robot {
        app: App,
        ctx: egui::Context,
        time: f64,
        dir: PathBuf,
    }

    impl Robot {
        /// Scans `docs` (a.txt, inner\\b.txt) and `big.zip`, in a temp folder.
        fn new(name: &str) -> Self {
            let dir = sys::resolve(std::env::temp_dir()).join(format!("diskquilt-ui-{}-{name}", std::process::id()));
            std::fs::create_dir_all(dir.join("docs/inner")).unwrap();
            std::fs::write(dir.join("big.zip"), vec![1; 900_000]).unwrap();
            std::fs::write(dir.join("docs/a.txt"), vec![1; 300_000]).unwrap();
            std::fs::write(dir.join("docs/inner/b.txt"), vec![1; 200_000]).unwrap();
            let ctx = egui::Context::default();
            let settings = Settings { live: false, ..Settings::default() };
            let app = App::with(ctx.clone(), 0, settings, Some(dir.with_extension("history")), Some(dir.clone()));
            let mut robot = Robot { app, ctx, time: 0.0, dir };
            let start = Instant::now();
            while robot.app.scanning.is_some() || robot.app.tree.is_none() {
                assert!(start.elapsed().as_secs() < 20, "scan never finished");
                std::thread::sleep(Duration::from_millis(5));
                robot.frame(vec![]);
            }
            robot
        }

        /// Draw one frame; returns all text on screen.
        fn frame(&mut self, events: Vec<egui::Event>) -> String {
            self.time += 0.1;
            let modifiers = egui::Modifiers::default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0))),
                time: Some(self.time),
                modifiers,
                events,
                ..Default::default()
            };
            let app = &mut self.app;
            let out = self.ctx.run_ui(input, |ui| app.draw(ui));
            let mut text = String::new();
            fn collect(s: &Shape, text: &mut String) {
                match s {
                    Shape::Text(t) => text.push_str(&format!("{}\n", t.galley.text())),
                    Shape::Vec(v) => v.iter().for_each(|s| collect(s, text)),
                    _ => {}
                }
            }
            out.shapes.iter().for_each(|s| collect(&s.shape, &mut text));
            text
        }

        fn settle(&mut self) -> String {
            (0..8).map(|_| self.frame(vec![])).last().unwrap()
        }

        fn click(&mut self, pos: Pos2, button: egui::PointerButton, times: usize) -> String {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            for _ in 0..times {
                for pressed in [true, false] {
                    let e = egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
                    self.frame(vec![e]);
                }
            }
            self.settle()
        }

        fn key(&mut self, key: Key) -> String {
            for pressed in [true, false] {
                let e = egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Default::default() };
                self.frame(vec![e]);
            }
            self.settle()
        }

        /// A point on the named item that belongs to it and not to something inside it.
        fn at(&self, name: &str) -> Pos2 {
            let tree = self.app.tree.as_ref().unwrap();
            let tiles = &self.app.view.as_ref().unwrap().tiles;
            let t = tiles.iter().find(|t| matches!(t.item, Item::Node(n) if tree.name(n) == name)).expect(name);
            if t.open { t.rect.min + vec2(30.0, 6.0) } else { t.rect.center() }
        }

        fn selected(&self) -> Vec<String> {
            let tree = self.app.tree.as_ref().unwrap();
            self.app.selection.iter().map(|&i| tree.name(i)).collect()
        }
    }

    impl Drop for Robot {
        fn drop(&mut self) {
            self.app.watcher = None;
            let _ = std::fs::remove_dir_all(&self.dir);
            let _ = std::fs::remove_dir_all(self.dir.with_extension("history"));
        }
    }

    use egui::PointerButton::{Primary, Secondary};

    #[test]
    fn shows_names_and_details_on_hover() {
        let mut r = Robot::new("hover");
        let text = r.settle();
        for name in ["big.zip", "docs", "a.txt", "b.txt"] {
            assert!(text.contains(name), "{name} missing in:\n{text}");
        }
        let p = r.at("a.txt");
        r.frame(vec![egui::Event::PointerMoved(p)]);
        let text = r.settle();
        assert!(text.contains(&native("docs/a.txt")) && text.contains("Changed 20"), "no tooltip in:\n{text}");
    }

    #[test]
    fn double_click_zooms_and_backspace_returns() {
        let mut r = Robot::new("zoom");
        r.click(r.at("docs"), Primary, 2);
        assert_eq!(r.app.tree.as_ref().unwrap().name(r.app.zoom), "docs");
        assert!(!r.settle().contains("big.zip"));
        r.key(Key::Backspace);
        assert_eq!(r.app.zoom, ROOT);
        assert_eq!(r.selected(), ["docs"]);
    }

    #[test]
    fn select_then_quick_double_click_zooms_once() {
        // Presses and releases `gaps` seconds apart; returns the folder shown afterwards
        // and whether the last click opened something.
        let shown = |name: &str, gaps: [f64; 3]| {
            let mut r = Robot::new(name);
            // Without the animation, which ignores clicks while it runs.
            r.app.system_animations = false;
            let pos = r.at("inner");
            r.frame(vec![egui::Event::PointerMoved(pos)]);
            r.time += 5.0;
            for gap in gaps {
                r.time += gap - 0.2;
                for pressed in [true, false] {
                    let e = egui::Event::PointerButton { pos, button: Primary, pressed, modifiers: Default::default() };
                    r.frame(vec![e]);
                }
            }
            r.settle();
            let at = r.app.tree.as_ref().unwrap().path(r.app.zoom).strip_prefix(&r.dir).unwrap().to_path_buf();
            (at, r.app.click_opened)
        };
        let inner = PathBuf::from("docs").join("inner");
        assert_eq!(shown("pause", [1.0, 0.35, 0.2]), (inner.clone(), true));
        assert_eq!(shown("triple", [1.0, 0.2, 0.2]), (inner, false));
    }

    #[test]
    fn zoom_animation_moves_then_settles() {
        let mut r = Robot::new("anim");
        r.app.system_animations = true;
        r.settle();
        let docs = r.app.tree.as_ref().unwrap().find_child(ROOT, "docs").unwrap();
        r.app.zoom_to(docs);
        r.frame(vec![]);
        let z = r.app.zooming.as_ref().expect("zooming in animates");
        assert!(z.inward && z.slot.is_positive());
        // A click while blocks are moving must not select anything.
        for pressed in [true, false] {
            let e = egui::Event::PointerButton { pos: pos2(600.0, 400.0), button: Primary, pressed, modifiers: Default::default() };
            r.frame(vec![egui::Event::PointerMoved(pos2(600.0, 400.0)), e]);
        }
        assert!(r.app.zooming.is_some() && r.app.selection.is_empty());
        assert!(r.settle().contains("a.txt"));
        assert!(r.app.zooming.is_none());

        r.app.zoom_out();
        r.frame(vec![]);
        assert!(!r.app.zooming.as_ref().expect("zooming out animates").inward);
        assert!(r.settle().contains("big.zip"));

        r.app.settings.animate = false;
        r.frame(vec![]);
        r.app.zoom_to(docs);
        r.frame(vec![]);
        assert!(r.app.zooming.is_none(), "the setting turns it off");
    }

    #[test]
    fn stretching_maps_corners() {
        let (a, b) = (Rect::from_min_max(pos2(10.0, 20.0), pos2(30.0, 60.0)), Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 80.0)));
        assert_eq!(stretch(a.min, a, b), b.min);
        assert_eq!(stretch(a.max, a, b), b.max);
        assert_eq!(a.lerp_towards(&b, 0.0), a);
        assert_eq!(a.lerp_towards(&b, 1.0), b);
    }

    #[test]
    fn right_click_selects_and_opens_menu() {
        let mut r = Robot::new("menu");
        let text = r.click(r.at("a.txt"), Secondary, 1);
        assert_eq!(r.selected(), ["a.txt"]);
        for entry in [sys::FILE_MANAGER, "Copy Path", sys::PROPERTIES, "Delete…"] {
            assert!(text.contains(entry), "{entry} missing in:\n{text}");
        }
    }

    #[test]
    fn delete_asks_first_and_escape_cancels() {
        let mut r = Robot::new("ask");
        r.click(r.at("docs"), Primary, 1);
        let text = r.key(Key::Delete);
        assert!(text.contains(&format!("to the {BIN}?")) && text.contains("2 files"), "{text}");
        r.key(Key::Enter);
        assert!(r.app.busy.is_none(), "Enter alone must never confirm");
        r.key(Key::Escape);
        assert!(r.app.dialog.is_none());
        assert!(r.dir.join("docs/a.txt").exists());
    }

    #[test]
    fn protected_items_and_disabled_delete_are_refused() {
        let mut r = Robot::new("blocked");
        // Pretend the scanned folder is the user's profile, so its parent chain is off limits.
        let docs = r.dir.join("docs");
        r.app.rules = Arc::new(Rules::for_test(None, Some(docs)));
        r.click(r.at("docs"), Primary, 1);
        let text = r.key(Key::Delete);
        assert!(text.contains("can't be deleted") && !text.contains("Move to "), "{text}");
        r.key(Key::Escape);
        r.app.settings.allow_delete = false;
        r.click(r.at("a.txt"), Primary, 1);
        r.key(Key::Delete);
        assert!(r.app.dialog.is_none());
    }

    impl Robot {
        fn until(&mut self, what: &str, done: impl Fn(&App) -> bool) -> String {
            let start = Instant::now();
            while !done(&self.app) {
                assert!(start.elapsed().as_secs() < 15, "gave up waiting: {what}");
                std::thread::sleep(Duration::from_millis(20));
                self.frame(vec![]);
            }
            self.settle()
        }

        fn total(&self) -> u64 {
            self.app.tree.as_ref().unwrap().node(ROOT).logical
        }

        fn ask(&mut self, tool: &str, args: serde_json::Value) -> mcp::Answer {
            let a = self.app.answer(tool, &args);
            self.settle();
            a
        }
    }

    #[test]
    fn typing_searches_and_never_deletes() {
        let mut r = Robot::new("search");
        r.click(r.at("big.zip"), Primary, 1);
        let ctrl = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
        let e = egui::Event::Key { key: Key::F, physical_key: None, pressed: true, repeat: false, modifiers: ctrl };
        // Ctrl+F reads the modifiers of the whole frame.
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0))),
            time: Some(r.time + 0.1),
            modifiers: ctrl,
            events: vec![e],
            ..Default::default()
        };
        let app = &mut r.app;
        let _ = r.ctx.run_ui(input, |ui| app.draw(ui));
        r.time += 0.1;
        r.settle();
        r.frame(vec![egui::Event::Text("b.t".into())]);
        r.settle();
        assert_eq!(r.app.found.as_ref().map(|f| f.count), Some(1));
        r.key(Key::Delete);
        assert!(r.app.dialog.is_none(), "Delete while typing must not reach the files");
        r.key(Key::Enter);
        assert_eq!(r.selected(), ["b.txt"]);
    }

    #[test]
    fn follows_changes_on_disk() {
        let mut r = Robot::new("live");
        r.app.settings.live = true;
        r.click(r.at("docs"), Primary, 2);
        assert_eq!(r.total(), 1_400_000);
        std::thread::sleep(Duration::from_millis(400));
        std::fs::create_dir_all(r.dir.join("docs/fresh/deep")).unwrap();
        std::fs::write(r.dir.join("docs/fresh/deep/c.bin"), vec![1; 700_000]).unwrap();
        std::fs::remove_file(r.dir.join("big.zip")).unwrap();
        let text = r.until("new folder", |a| a.tree.as_ref().unwrap().node(ROOT).logical == 1_200_000);
        assert!(text.contains("fresh"), "{text}");
        let tree = r.app.tree.as_ref().unwrap();
        assert_eq!(tree.name(r.app.zoom), "docs", "the view stays where it was");
        assert!(tree.lookup(&r.dir.join("big.zip")).is_none());
    }

    #[test]
    fn shows_what_grew_since_the_last_scan() {
        let mut r = Robot::new("grew");
        std::fs::write(r.dir.join("docs/a.txt"), vec![1; 9 << 20]).unwrap();
        // Snapshots are named by time, so let the clock move on.
        std::thread::sleep(Duration::from_millis(20));
        r.key(Key::F5);
        r.until("second scan", |a| a.scanning.is_none());
        r.app.toggle_panel(Panel::Growth);
        let text = r.settle();
        assert!(text.contains("Biggest changes") && text.contains("+9.00 MB"), "{text}");
        let v = r.ask("what_grew", serde_json::json!({})).unwrap();
        assert!(v["changes"][0]["path"].as_str().unwrap().ends_with(&native("docs/a.txt")), "{v}");
    }

    #[test]
    fn duplicates_are_listed_and_last_copies_guarded() {
        let mut r = Robot::new("dupes");
        for name in ["one.bin", "docs/two.bin"] {
            std::fs::write(r.dir.join(name), vec![3; 4 << 20]).unwrap();
        }
        r.key(Key::F5);
        r.until("rescan", |a| a.scanning.is_none());
        r.app.toggle_panel(Panel::Duplicates);
        let text = r.until("comparison", |a| a.dupes.as_ref().is_some_and(|d| !d.running));
        assert!(text.contains("one.bin") && text.contains("4.00 MB could be freed"), "{text}");
        r.app.select_extras(0);
        assert_eq!(r.selected().len(), 1);
        assert!(!r.key(Key::Delete).contains("No copy would be left"));
        r.key(Key::Escape);
        let tree = r.app.tree.as_ref().unwrap();
        r.app.selection = ["one.bin", "docs/two.bin"].iter().map(|n| tree.lookup(&r.dir.join(n)).unwrap()).collect();
        assert!(r.key(Key::Delete).contains("No copy would be left"));
        r.key(Key::Escape);
        assert!(r.dir.join("one.bin").exists());
    }

    #[test]
    fn assistants_can_ask_and_steer_but_not_delete() {
        use serde_json::json;
        let mut r = Robot::new("assist");
        let dir = r.dir.display().to_string();
        let v = r.ask("status", json!({})).unwrap();
        assert_eq!((v["running"].clone(), v["files"].clone()), (json!(false), json!(3)));
        let v = r.ask("list_folder", json!({})).unwrap();
        assert!(v["items"][0]["path"].as_str().unwrap().ends_with("big.zip"), "{v}");
        let v = r.ask("largest_files", json!({ "extension": ".TXT", "limit": 1 })).unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        assert!(v["items"][0]["path"].as_str().unwrap().ends_with("a.txt"), "{v}");
        assert_eq!(r.ask("largest_files", json!({ "unchanged_for_days": 5 })).unwrap()["items"], json!([]));
        assert_eq!(r.ask("search", json!({ "query": "*.txt" })).unwrap()["matches"], 2);
        assert!(r.ask("item_info", json!({ "path": format!("{dir}/nope") })).is_err());
        assert!(r.ask("made_up", json!({})).is_err());

        let b = native(&format!("{dir}/docs/inner/b.txt"));
        assert!(r.ask("show_in_window", json!({ "path": b })).is_err(), "a wrong argument must not claim success");
        r.ask("show_in_window", json!({ "paths": [b], "search": "txt" })).unwrap();
        assert_eq!(r.selected(), ["b.txt"]);
        assert_eq!(r.app.query, "txt");

        let v = r.ask("suggest_cleanup", json!({ "paths": [b], "reason": "Old notes" })).unwrap();
        assert!(v["status"].as_str().unwrap().contains("Waiting"), "{v}");
        let text = r.settle();
        assert!(text.contains("Suggested by your AI assistant") && text.contains("Old notes"), "{text}");
        assert!(r.ask("suggest_cleanup", json!({ "paths": [b], "reason": "again" })).is_err());
        assert!(Path::new(&b).exists() && r.app.busy.is_none(), "nothing happens without the user");
        r.key(Key::Escape);
        assert!(r.ask("status", json!({})).unwrap()["last_cleanup"].as_str().unwrap().contains("declined"));

        r.app.settings.assistants = false;
        assert!(r.ask("status", json!({})).is_err());
    }

    #[test]
    fn formats_numbers() {
        assert_eq!(bytes(0), "0 bytes");
        assert_eq!(bytes(1000), "0.98 KB");
        assert_eq!(bytes(1536), "1.50 KB");
        assert_eq!(bytes(45 << 30), "45.0 GB");
        assert_eq!(bytes(931 << 30), "931 GB");
        assert_eq!(count(999), "999");
        assert_eq!(count(1234567), "1,234,567");
    }
}
