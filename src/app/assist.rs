//! Answers for AI assistants. See `mcp.rs` for how they get here.

use super::*;
use crate::tree::DENIED;
use serde_json::{Value, json};

fn limit(args: &Value) -> usize {
    args["limit"].as_u64().unwrap_or(20).clamp(1, 200) as usize
}

fn paths(args: &Value) -> Vec<&str> {
    args["paths"].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

fn find(tree: &Tree, path: &str) -> Result<NodeId, String> {
    let p = sys::normalize(path.as_ref());
    // The folders above may be reached through a link; the item itself is never followed.
    let real = || Some(sys::resolve(p.parent()?.to_path_buf()).join(p.file_name()?));
    tree.lookup(&p)
        .or_else(|| tree.lookup(&real()?))
        .ok_or_else(|| format!("{path} is not in the scanned location ({}).", tree.base.display()))
}

fn date(filetime: i64) -> Option<String> {
    sys::local_time(filetime).map(|(d, t)| format!("{d} {t}"))
}

fn brief(tree: &Tree, id: NodeId) -> Value {
    let n = tree.node(id);
    let mut v = json!({
        "path": tree.path(id).display().to_string(),
        "kind": if n.has(LINK) { "link" } else if n.is_dir() { "folder" } else { "file" },
        "bytes": n.size,
        "size": bytes(n.size),
        "modified": date(n.modified),
    });
    if n.is_dir() {
        v["files"] = json!(n.files);
    }
    v
}

impl App {
    pub(super) fn answer(&mut self, tool: &str, args: &Value) -> mcp::Answer {
        if !self.settings.assistants {
            return Err("The user has turned off assistant access in DiskQuilt's Setup.".into());
        }
        match tool {
            "status" => return Ok(self.describe()),
            "scan" => return self.scan_for(args),
            _ => {}
        }
        if self.scanning.is_some() {
            return Err("A scan is still running. Call `scan` with the same path to wait for it.".into());
        }
        let Some(tree) = &self.tree else {
            return Err("Nothing has been scanned yet. Call `scan` first.".into());
        };
        let place = || args["path"].as_str().map_or(Ok(ROOT), |p| find(tree, p));
        match tool {
            "list_folder" => {
                let id = place()?;
                let items: Vec<_> = tree.children(id).take(limit(args)).map(|c| brief(tree, c)).collect();
                Ok(json!({ "folder": brief(tree, id), "items_in_total": tree.children(id).count(), "items": items }))
            }
            "largest_files" => Ok(largest(tree, place()?, args)),
            "search" => {
                let query = args["query"].as_str().unwrap_or("");
                let f = search(tree, query).ok_or("The query is empty.")?;
                let items: Vec<_> = f.top.iter().take(limit(args)).map(|&i| brief(tree, i)).collect();
                Ok(json!({ "matches": f.count, "bytes": f.bytes, "size": bytes(f.bytes), "largest": items }))
            }
            "item_info" => {
                args["path"].as_str().ok_or("`path` is required.")?;
                Ok(self.info(tree, place()?))
            }
            "what_grew" => self.grew_for(args),
            "find_duplicates" => {
                let id = place()?;
                self.duplicates_for(id, args)
            }
            "show_in_window" => {
                let ids: Vec<NodeId> = paths(args).into_iter().map(|p| find(tree, p)).collect::<Result<_, _>>()?;
                if self.dialog.is_some() {
                    return Err("The user has a dialog open. Try again later.".into());
                }
                if ids.is_empty() && !args["search"].is_string() {
                    return Err("Nothing to show: give `paths` (a list) or `search`.".into());
                }
                if let Some(q) = args["search"].as_str() {
                    self.query = q.to_owned();
                    self.revision += 1;
                }
                if let Some(&first) = ids.first() {
                    // One item: bring it into view. Several: show the folder they share.
                    let tree = self.tree.as_ref().unwrap();
                    let mut common = first;
                    while !ids.iter().all(|&i| i != common && tree.is_within(i, common)) && common != ROOT {
                        common = tree.node(common).parent;
                    }
                    if ids.len() == 1 && tree.node(first).is_dir() && tree.node(first).size > 0 {
                        self.zoom_to(first);
                    } else if ids.len() == 1 {
                        self.show(first);
                    } else {
                        self.zoom = common;
                        self.selection = ids;
                    }
                }
                Ok(json!({ "shown": true }))
            }
            "suggest_cleanup" => self.suggest(args),
            _ => Err(format!("Unknown tool {tool}")),
        }
    }

    fn describe(&self) -> Value {
        let drives: Vec<_> = sys::local_drives()
            .into_iter()
            .map(|(root, s)| json!({ "path": root.display().to_string(), "free": bytes(s.free), "total": bytes(s.total) }))
            .collect();
        let mut v = json!({ "running": self.scanning.is_some(), "drives": drives, "last_cleanup": self.last_cleanup });
        if let Some(s) = &self.scanning {
            v["scanning"] = json!({
                "path": s.path.display().to_string(),
                "files_so_far": s.progress.files.load(Relaxed),
                "size_so_far": bytes(s.progress.bytes.load(Relaxed)),
            });
            return v;
        }
        let Some(tree) = &self.tree else { return v };
        v["scanned"] = json!(tree.base.display().to_string());
        v["files"] = json!(tree.node(ROOT).files);
        v["size"] = json!(bytes(tree.node(ROOT).size));
        v["follows_changes_live"] = json!(self.watcher.is_some());
        v["unreadable_folders"] = json!(self.denied);
        v["recycle_bin"] = json!({ "items": self.bin.items, "size": bytes(self.bin.bytes) });
        if let Some(s) = self.volume {
            v["free_space"] = json!(bytes(s.free));
            v["in_use_but_not_visible_as_files"] = json!(bytes((s.total - s.free).saturating_sub(tree.node(ROOT).size)));
        }
        v["showing"] = json!(tree.path(self.zoom).display().to_string());
        v["selected_by_user"] = self.selection.iter().take(50).map(|&i| brief(tree, i)).collect();
        v["waiting_for_user_to_confirm_cleanup"] = json!(matches!(self.dialog, Some(Dialog::Delete(_))));
        v["earlier_scans"] = json!(self.earlier_dates());
        v
    }

    fn scan_for(&mut self, args: &Value) -> mcp::Answer {
        let path = sys::resolve(sys::normalize(args["path"].as_str().ok_or("`path` is required.")?.as_ref()));
        let poll = args["poll"] == json!(true);
        if let Some(s) = &self.scanning {
            if history::same_base(&s.path, &path) {
                return Ok(self.describe());
            }
            return Err(format!("DiskQuilt is busy scanning {}.", s.path.display()));
        }
        let loaded = self.tree.as_ref().is_some_and(|t| history::same_base(&t.base, &path));
        if poll && !loaded {
            return Err(match &self.dialog {
                Some(Dialog::Error(e)) => e.clone(),
                _ => "The scan was cancelled.".into(),
            });
        }
        if loaded && (poll || args["again"] != json!(true)) {
            return Ok(self.describe());
        }
        if self.busy.is_some() || !matches!(self.dialog, None | Some(Dialog::Open)) {
            return Err("The user is in the middle of something in DiskQuilt. Try again later.".into());
        }
        if !path.is_dir() {
            return Err(format!("{} is not a folder.", path.display()));
        }
        self.start_scan(path);
        Ok(self.describe())
    }

    fn info(&self, tree: &Tree, id: NodeId) -> Value {
        let n = tree.node(id);
        let path = tree.path(id);
        let mut v = brief(tree, id);
        let (allowed, note) = match self.rules.check(&path, n.attributes & 4 != 0) {
            Verdict::Allow => (true, None),
            Verdict::Warn(w) => (true, Some(w)),
            Verdict::Block(w) => (false, Some(w)),
        };
        v["can_be_deleted_here"] = json!(allowed);
        v["caution"] = json!(note);
        v["apparent_bytes"] = json!(n.logical);
        let flags = [(HARDLINK, "hard-linked"), (DUPLICATE, "counted under another name"), (DENIED, "could not be read")];
        v["notes"] = flags.iter().filter(|f| n.has(f.0)).map(|f| f.1).collect();
        v
    }

    fn grew_for(&mut self, args: &Value) -> mcp::Answer {
        let n = args["compare_with"].as_u64().unwrap_or(0) as usize;
        if self.earlier.is_empty() {
            return Err("There is no earlier scan of this location to compare with.".into());
        }
        if n >= self.earlier.len() {
            return Err(format!("Only {} earlier scans are stored.", self.earlier.len()));
        }
        if self.growth.as_ref().is_none_or(|g| g.chosen != n) {
            self.load_growth(n);
        }
        let (Some(tree), Some(g)) = (&self.tree, &mut self.growth) else {
            return Err("The earlier scan could not be read.".into());
        };
        g.refresh(tree);
        let changes: Vec<_> = g
            .changes
            .iter()
            .take(limit(args))
            .map(|&(id, d)| {
                let mut v = brief(tree, id);
                v["change_bytes"] = json!(d);
                v["change"] = json!(panels::signed(d));
                v["is_new"] = json!(g.is_new(tree, id));
                v
            })
            .collect();
        Ok(json!({
            "since": g.since,
            "total_change": panels::signed(g.total(tree)),
            "changes": changes,
            "earlier_scans": self.earlier_dates(),
        }))
    }

    fn duplicates_for(&mut self, id: NodeId, args: &Value) -> mcp::Answer {
        let under = self.tree.as_ref().unwrap().path(id);
        if self.dupes.as_ref().is_none_or(|d| d.under != under) {
            if args["poll"] == json!(true) {
                return Err("The user started a different duplicate search.".into());
            }
            self.panel = Some(Panel::Duplicates);
            self.find_duplicates(id);
        }
        let d = self.dupes.as_ref().unwrap();
        let sets: Vec<_> = d
            .groups
            .iter()
            .take(limit(args))
            .map(|g| {
                json!({
                    "size_each": bytes(g.size),
                    "could_free_bytes": g.spare(),
                    "copies": g.files.iter().map(|f| f.path.display().to_string()).collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(json!({
            "running": d.running,
            "compared": bytes(d.progress.done.load(Relaxed)),
            "to_compare": bytes(d.progress.total.load(Relaxed)),
            "sets_found": d.groups.len(),
            "could_free": bytes(d.spare()),
            "sets": sets,
        }))
    }

    /// Opens the normal delete confirmation. Only the user can go on from there.
    fn suggest(&mut self, args: &Value) -> mcp::Answer {
        if !self.settings.allow_delete {
            return Err("The user has turned off deleting in DiskQuilt's Setup.".into());
        }
        if self.dialog.is_some() || self.busy.is_some() {
            return Err("DiskQuilt is waiting for the user or busy. Try again later.".into());
        }
        let tree = self.tree.as_ref().unwrap();
        let wanted = paths(args);
        if wanted.is_empty() {
            return Err("`paths` is empty.".into());
        }
        let ids: Vec<NodeId> = wanted.into_iter().map(|p| find(tree, p)).collect::<Result<_, _>>()?;
        for &id in &ids {
            if let Verdict::Block(why) = self.rules.check(&tree.path(id), false) {
                return Err(format!("{} can't be deleted here: {why}", tree.path(id).display()));
            }
        }
        let reason: String = args["reason"].as_str().unwrap_or("No reason given").chars().take(400).collect();
        self.show(ids[0]);
        self.selection = ids;
        self.plan_delete(Some(reason));
        match &self.dialog {
            Some(Dialog::Delete(p)) if p.blocked.is_none() => {
                self.last_cleanup = None;
                self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
                Ok(json!({
                    "status": "Waiting for the user to confirm in DiskQuilt. Nothing has been deleted.",
                    "size": bytes(p.total),
                    "cautions": p.items.iter().filter_map(|i| i.note.as_ref().map(|n| format!("{}: {n}", i.path.display()))).collect::<Vec<_>>(),
                }))
            }
            Some(Dialog::Delete(p)) => {
                let why = p.blocked.clone().unwrap();
                self.dialog = None;
                Err(why)
            }
            _ => Err("DiskQuilt can't delete right now.".into()),
        }
    }
}

fn largest(tree: &Tree, under: NodeId, args: &Value) -> Value {
    let extension = args["extension"].as_str().map(|e| format!(".{}", e.trim_start_matches(['*', '.']).to_lowercase()));
    let before = args["unchanged_for_days"].as_i64().map(|d| history::now() - d.saturating_mul(864_000_000_000));
    let mut files: Vec<NodeId> = Vec::new();
    let mut stack = vec![under];
    while let Some(id) = stack.pop() {
        let n = tree.node(id);
        if n.is_dir() {
            stack.extend(tree.children(id));
        } else if n.size > 0 && before.is_none_or(|b| n.modified < b) {
            files.push(id);
        }
    }
    files.sort_unstable_by_key(|&i| std::cmp::Reverse(tree.node(i).size));
    let named = |&i: &NodeId| extension.as_ref().is_none_or(|e| tree.name(i).to_lowercase().ends_with(e));
    let (mut found, mut total, mut items) = (0u64, 0u64, Vec::new());
    for id in files.into_iter().filter(named) {
        found += 1;
        total += tree.node(id).size;
        if items.len() < limit(args) {
            items.push(brief(tree, id));
        }
    }
    json!({ "matching_files": found, "size_of_all": bytes(total), "items": items })
}
