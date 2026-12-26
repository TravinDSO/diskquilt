//! Search box and the side panels for growth and duplicates.

use super::*;
use crate::dupes::Group;
use crate::history::{Growth, Snapshot};

pub const GROWTH_LEGEND: [(&str, Color32); 4] = [("New", NEW), ("Grew", GREW), ("Shrank", SHRANK), ("Unchanged", SAME)];
const NEW: Color32 = Color32::from_rgb(240, 125, 115);
const GREW: Color32 = Color32::from_rgb(248, 180, 90);
const SHRANK: Color32 = Color32::from_rgb(125, 175, 245);
const SAME: Color32 = Color32::from_gray(205);

pub struct GrowthView {
    snapshot: Snapshot,
    growth: Growth,
    pub chosen: usize,
    pub since: String,
    pub changes: Vec<(NodeId, i64)>,
}

impl GrowthView {
    pub fn refresh(&mut self, tree: &Tree) {
        self.growth = Growth::compare(tree, &self.snapshot);
        self.changes = self.growth.biggest(tree, 200);
    }

    pub fn total(&self, tree: &Tree) -> i64 {
        self.growth.delta(tree, ROOT)
    }

    pub fn is_new(&self, tree: &Tree, id: NodeId) -> bool {
        self.growth.is_new(tree, id)
    }

    pub fn color(&self, tree: &Tree, id: NodeId) -> Color32 {
        if self.is_new(tree, id) {
            return NEW;
        }
        let d = self.growth.delta(tree, id);
        // A change of a third or more of the size gets the full color.
        let part = (d.unsigned_abs() as f32 / tree.node(id).size.max(1) as f32 * 3.0).clamp(0.3, 1.0);
        match d.signum() {
            1 => mix(SAME, GREW, part),
            -1 => mix(SAME, SHRANK, part),
            _ => SAME,
        }
    }

    pub fn describe(&self, tree: &Tree, id: NodeId) -> String {
        let d = self.growth.delta(tree, id);
        let size = bytes(d.unsigned_abs());
        match d.signum() {
            _ if self.is_new(tree, id) => format!("New since {}", self.since),
            1 => format!("Grew {size} since {}", self.since),
            -1 => format!("Shrank {size} since {}", self.since),
            _ => format!("Unchanged since {}", self.since),
        }
    }
}

pub struct DupesView {
    pub under: PathBuf,
    pub running: bool,
    pub progress: Arc<dupes::Progress>,
    /// Most spare space first.
    pub groups: Vec<Group>,
}

impl DupesView {
    pub fn add(&mut self, mut g: Group) {
        // The tidiest place, usually the original, comes first.
        g.files.sort_by_key(|f| (f.path.components().count(), f.path.clone()));
        let at = self.groups.partition_point(|x| x.spare() >= g.spare());
        self.groups.insert(at, g);
    }

    /// Forget copies that were deleted or changed since they were compared.
    pub fn refresh(&mut self, tree: &Tree) {
        for g in &mut self.groups {
            let size = g.size;
            g.files.retain(|f| {
                tree.lookup(&f.path).is_some_and(|i| tree.node(i).logical == size && tree.node(i).modified == f.modified)
            });
        }
        self.groups.retain(|g| g.files.len() > 1);
    }

    pub fn spare(&self) -> u64 {
        self.groups.iter().map(Group::spare).sum()
    }
}

pub fn signed(d: i64) -> String {
    format!("{}{}", if d < 0 { "−" } else { "+" }, bytes(d.unsigned_abs()))
}

fn when(s: &Stamp) -> String {
    sys::local_time(s.time).map_or_else(|| "earlier".into(), |(d, t)| format!("{d} {t}"))
}

impl App {
    pub(super) fn toggle_panel(&mut self, panel: Panel) {
        self.panel = (self.panel != Some(panel)).then_some(panel);
        self.revision += 1;
        match self.panel {
            Some(Panel::Growth) if self.growth.is_none() => self.load_growth(0),
            Some(Panel::Duplicates) if self.dupes.is_none() => self.find_duplicates(self.zoom),
            _ => {}
        }
    }

    /// Compare with the `n`th earlier scan.
    pub(super) fn load_growth(&mut self, n: usize) {
        self.revision += 1;
        self.growth = None;
        let (Some(stamp), Some(tree)) = (self.earlier.get(n), &self.tree) else { return };
        match stamp.load() {
            Ok(snapshot) => {
                let mut g =
                    GrowthView { snapshot, growth: Growth::default(), chosen: n, since: when(stamp), changes: Vec::new() };
                g.refresh(tree);
                self.growth = Some(g);
            }
            Err(e) => self.dialog = Some(Dialog::Error(format!("Could not read the earlier scan: {e}"))),
        }
    }

    pub(super) fn earlier_dates(&self) -> Vec<String> {
        self.earlier.iter().map(when).collect()
    }

    pub(super) fn find_duplicates(&mut self, under: NodeId) {
        self.stop_duplicates();
        let Some(tree) = &self.tree else { return };
        self.dupes_run += 1;
        let run = self.dupes_run;
        let sets = dupes::candidates(tree, under);
        let progress = Arc::new(dupes::Progress::default());
        self.dupes =
            Some(DupesView { under: tree.path(under), running: true, progress: progress.clone(), groups: Vec::new() });
        let (tx, ctx, rules) = (self.tx.clone(), self.ctx.clone(), self.rules.clone());
        self.spawn(move || {
            dupes::find(sets, &rules, &progress, |group| {
                let _ = tx.send(Event::Duplicate { run, group });
                ctx.request_repaint();
            });
            Event::DuplicatesDone { run }
        });
    }

    pub(super) fn stop_duplicates(&mut self) {
        if let Some(d) = &mut self.dupes {
            d.progress.cancel.store(true, Relaxed);
            d.running = false;
        }
    }

    /// Select every copy in a set except the first one listed.
    pub(super) fn select_extras(&mut self, group: usize) {
        if let (Some(tree), Some(g)) = (&self.tree, self.dupes.as_ref().and_then(|d| d.groups.get(group))) {
            self.selection = g.files.iter().skip(1).filter_map(|f| tree.lookup(&f.path)).collect();
        }
    }

    pub(super) fn search_box(&mut self, ui: &mut Ui) {
        let edit = egui::TextEdit::singleline(&mut self.query).hint_text(format!("Search ({}+F)", sys::COMMAND_KEY)).desired_width(150.0);
        let r = ui.add(edit).on_hover_text("Lights up matching names. Use * and ? as wildcards.\nEnter steps through the largest matches.");
        if std::mem::take(&mut self.focus_search) {
            r.request_focus();
        }
        if r.changed() {
            self.revision += 1;
            self.found_at = 0;
            // The status bar shows the selection first, which would hide the match count.
            self.selection.clear();
        }
        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            r.request_focus();
            if let Some(top) = self.found.as_ref().map(|f| &f.top).filter(|t| !t.is_empty()) {
                let id = top[self.found_at % top.len()];
                self.found_at += 1;
                self.show(id);
            }
        }
        if !self.query.is_empty() && ui.small_button("×").on_hover_text("Clear search").clicked() {
            self.query.clear();
            self.revision += 1;
        }
    }

    pub(super) fn side_panel(&mut self, ui: &mut Ui) {
        let Some(panel) = self.panel else { return };
        egui::Panel::right("side").resizable(true).default_size(340.0).min_size(240.0).show(ui, |ui| {
            ui.add_space(4.0);
            match panel {
                Panel::Growth => self.growth_panel(ui),
                Panel::Duplicates => self.dupes_panel(ui),
            }
        });
    }

    fn growth_panel(&mut self, ui: &mut Ui) {
        ui.heading("What grew");
        if self.earlier.is_empty() {
            ui.label("This is the first scan of this location. Scan it again later to see what changed in between.");
            return;
        }
        let dates = self.earlier_dates();
        let mut chosen = self.growth.as_ref().map_or(0, |g| g.chosen);
        let before = chosen;
        ui.horizontal(|ui| {
            let label = ui.label("Compared with").id;
            egui::ComboBox::from_id_salt("earlier-scans")
                .selected_text(dates.get(chosen).cloned().unwrap_or_default())
                .show_ui(ui, |ui| {
                    for (i, d) in dates.iter().enumerate() {
                        ui.selectable_value(&mut chosen, i, d);
                    }
                })
                .response
                .labelled_by(label);
        });
        if chosen != before {
            self.load_growth(chosen);
        }
        let mut go = None;
        if let (Some(g), Some(tree)) = (&self.growth, &self.tree) {
            ui.label(format!("{} in total", signed(g.total(tree))));
            ui.separator();
            ui.strong("Biggest changes");
            if g.changes.is_empty() {
                ui.label("Nothing changed by 1 MB or more.");
            }
            let row = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
            egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, row, g.changes.len(), |ui, rows| {
                for &(id, d) in &g.changes[rows] {
                    if !tree.is_live(id) {
                        ui.label("");
                        continue;
                    }
                    let mark = if g.is_new(tree, id) { "  new" } else { "" };
                    let text = format!("{}{mark}   {}", signed(d), tree.name(id));
                    let on = self.selection == [id];
                    if ui.add(Button::selectable(on, text).truncate()).on_hover_text(tree.path(id).display().to_string()).clicked() {
                        go = Some(id);
                    }
                }
            });
        }
        if let Some(id) = go {
            self.show(id);
        }
    }

    fn dupes_panel(&mut self, ui: &mut Ui) {
        ui.heading("Duplicates");
        let (mut go, mut extras, mut stop) = (None, None, false);
        if let (Some(d), Some(tree)) = (&self.dupes, &self.tree) {
            ui.label(format!("Identical files over 1 MB in {}", d.under.display()));
            if d.running {
                let (done, total) = (d.progress.done.load(Relaxed), d.progress.total.load(Relaxed));
                let part = if total == 0 { 0.0 } else { done as f32 / total as f32 };
                ui.horizontal(|ui| {
                    stop = ui.button("Stop").clicked();
                    ui.add(ProgressBar::new(part).text(format!("Comparing, {} of {}", bytes(done), bytes(total))));
                });
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }
            ui.strong(format!("{} could be freed", bytes(d.spare())));
            ui.separator();
            if d.groups.is_empty() && !d.running {
                ui.label("No duplicates found.");
            }
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                for (n, g) in d.groups.iter().enumerate().take(200) {
                    ui.horizontal(|ui| {
                        ui.strong(format!("{} × {}", g.files.len(), bytes(g.size)));
                        if ui.small_button("Select extras").on_hover_text("Selects every copy except the first one listed").clicked() {
                            extras = Some(n);
                        }
                    });
                    for f in &g.files {
                        let Some(id) = tree.lookup(&f.path) else { continue };
                        // Name first: a long path would be cut off right where the copies differ.
                        let folder = f.path.parent().unwrap_or(&f.path);
                        let folder = folder.strip_prefix(&d.under).unwrap_or(folder).display().to_string();
                        let shown = format!("{}  in {}", tree.name(id), if folder.is_empty() { "this folder" } else { &folder });
                        let on = self.selection.contains(&id);
                        if ui.add(Button::selectable(on, shown).truncate()).on_hover_text(f.path.display().to_string()).clicked() {
                            go = Some((id, ui.input(|i| i.modifiers.command)));
                        }
                    }
                    ui.add_space(6.0);
                }
                if d.groups.len() > 200 {
                    ui.weak(format!("and {} smaller sets", count(d.groups.len() as u64 - 200)));
                }
            });
        }
        if !self.dupes.as_ref().is_some_and(|d| d.running) {
            egui::Panel::bottom("dupes-again").show(ui, |ui| {
                ui.add_space(4.0);
                let here = self.tree.as_ref().map(|t| t.name(self.zoom)).unwrap_or_default();
                if ui.button(format!("Search again in {here}")).clicked() {
                    self.find_duplicates(self.zoom);
                }
            });
        }
        if stop {
            self.stop_duplicates();
        }
        if let Some(n) = extras {
            self.select_extras(n);
        }
        match go {
            Some((id, true)) => match self.selection.iter().position(|&s| s == id) {
                Some(at) => drop(self.selection.remove(at)),
                None => self.selection.push(id),
            },
            Some((id, false)) => self.show(id),
            None => {}
        }
    }
}
