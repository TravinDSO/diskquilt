//! Treemap geometry: nested boxes whose areas are proportional to size.

use crate::tree::{NodeId, Tree};
use eframe::egui::{Pos2, Rect, pos2, vec2};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Item {
    Node(NodeId),
    Free(u64),
    /// Space in use that the scan could not see.
    Unseen(u64),
}

#[derive(Clone, Copy, Debug)]
pub struct Tile {
    pub rect: Rect,
    pub item: Item,
    pub depth: u16,
    /// Height of the title strip; 0 for files and folders too small to have one.
    pub title: f32,
    /// Folder drawn with its contents, rather than as a plain block.
    pub open: bool,
}

pub struct Options {
    /// Smallest box side, in points.
    pub min_side: f32,
    pub title_height: f32,
    pub pixels_per_point: f32,
}

const BORDER: f32 = 2.0;

/// Lay out `items` in `area`. Parents always precede their contents.
pub fn layout(tree: &Tree, items: &[(Item, u64)], area: Rect, opt: &Options) -> Vec<Tile> {
    let mut l = Layout { tree, opt, tiles: Vec::new() };
    l.split(items, area, 0);
    l.tiles
}

pub fn children(tree: &Tree, id: NodeId) -> Vec<(Item, u64)> {
    // Sorted largest first, so everything after the first empty item is empty too.
    tree.children(id)
        .map(|c| (Item::Node(c), tree.node(c).size))
        .take_while(|&(_, s)| s > 0)
        .collect()
}

/// Topmost tile under `p`.
pub fn hit(tiles: &[Tile], p: Pos2) -> Option<usize> {
    tiles.iter().rposition(|t| t.rect.contains(p))
}

struct Layout<'a> {
    tree: &'a Tree,
    opt: &'a Options,
    tiles: Vec<Tile>,
}

impl Layout<'_> {
    /// Halve the list by size and the area along its longer side, until single items remain.
    fn split(&mut self, items: &[(Item, u64)], area: Rect, depth: u16) {
        if items.is_empty() || area.width().min(area.height()) < self.opt.min_side {
            return;
        }
        if let [(item, _)] = *items {
            return self.place(item, area, depth);
        }
        let total: f64 = items.iter().map(|i| i.1 as f64).sum();
        let mut head = 0.0;
        let mut cut = 0;
        while cut < items.len() - 1 {
            let next = head + items[cut].1 as f64;
            // Stop where the two halves are most even.
            if cut > 0 && (next - total / 2.0).abs() > (head - total / 2.0).abs() {
                break;
            }
            head = next;
            cut += 1;
        }
        let share = (head / total) as f32;
        let (mut a, mut b) = (area, area);
        if area.width() >= area.height() {
            a.max.x = self.snap(area.min.x + area.width() * share);
            b.min.x = a.max.x;
        } else {
            a.max.y = self.snap(area.min.y + area.height() * share);
            b.min.y = a.max.y;
        }
        self.split(&items[..cut], a, depth);
        self.split(&items[cut..], b, depth);
    }

    fn snap(&self, v: f32) -> f32 {
        (v * self.opt.pixels_per_point).round() / self.opt.pixels_per_point
    }

    fn place(&mut self, item: Item, rect: Rect, depth: u16) {
        let at = self.tiles.len();
        self.tiles.push(Tile { rect, item, depth, title: 0.0, open: false });
        let Item::Node(id) = item else { return };
        if !self.tree.node(id).is_dir() {
            return;
        }
        let titled = rect.width() >= 32.0 && rect.height() >= self.opt.title_height + 10.0;
        let title = if titled { self.opt.title_height } else { 0.0 };
        let inner = Rect::from_min_max(
            pos2(rect.min.x + BORDER, rect.min.y + BORDER.max(title)),
            rect.max - vec2(BORDER, BORDER),
        );
        self.tiles[at].title = title;
        if inner.width() > 0.0 && inner.height() > 0.0 {
            self.split(&children(self.tree, id), inner, depth + 1);
        }
        self.tiles[at].open = self.tiles.len() > at + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::test_path;
    use crate::tree::{ROOT, tests::add};

    const OPT: Options = Options { min_side: 3.0, title_height: 14.0, pixels_per_point: 1.0 };
    const AREA: Rect = Rect { min: Pos2 { x: 0.0, y: 0.0 }, max: Pos2 { x: 1000.0, y: 700.0 } };

    #[test]
    fn areas_match_sizes_without_overlap() {
        let mut t = Tree::new(&test_path(r"C:\"), false);
        let names: Vec<String> = (0..40).map(|i| format!("f{i}")).collect();
        let items: Vec<_> = names.iter().enumerate().map(|(i, n)| (n.as_str(), false, (i as u64 + 1) * 1000, 0)).collect();
        add(&mut t, ROOT, &items);
        t.finalize();
        let tiles = layout(&t, &children(&t, ROOT), AREA, &OPT);
        assert_eq!(tiles.len(), 40);
        let total = t.node(ROOT).size as f32;
        for (i, a) in tiles.iter().enumerate() {
            let Item::Node(id) = a.item else { panic!() };
            let want = t.node(id).size as f32 / total * AREA.area();
            assert!((a.rect.area() - want).abs() < want * 0.1 + 60.0, "{} vs {want}", a.rect.area());
            assert!(AREA.contains_rect(a.rect));
            for b in &tiles[i + 1..] {
                assert!(a.rect.intersect(b.rect).area() <= 0.0 || !a.rect.intersect(b.rect).is_positive());
            }
        }
        let covered: f32 = tiles.iter().map(|t| t.rect.area()).sum();
        assert!((covered - AREA.area()).abs() < 1.0);
    }

    #[test]
    fn nesting_and_hit_testing() {
        let mut t = Tree::new(&test_path(r"C:\"), false);
        let d = add(&mut t, ROOT, &[("d", true, 0, 0), ("empty", false, 0, 0)]);
        add(&mut t, d, &[("x", false, 10, 0)]);
        t.finalize();
        let mut items = children(&t, ROOT);
        assert_eq!(items.len(), 1, "empty files are left out");
        items.push((Item::Free(10), 10));
        let tiles = layout(&t, &items, AREA, &OPT);
        let folder = tiles[0];
        assert!(folder.open && folder.title > 0.0);
        assert!(folder.rect.contains_rect(tiles[1].rect));
        assert_eq!(tiles[1].depth, 1);
        assert_eq!(hit(&tiles, folder.rect.min + vec2(20.0, 5.0)), Some(0));
        assert_eq!(hit(&tiles, folder.rect.center()), Some(1));
        assert_eq!(hit(&tiles, pos2(-5.0, 0.0)), None);
    }

    #[test]
    fn everything_empty_is_fine() {
        let mut t = Tree::new(&test_path(r"C:\"), false);
        t.finalize();
        assert!(layout(&t, &children(&t, ROOT), AREA, &OPT).is_empty());
    }
}
