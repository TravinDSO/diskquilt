//! Name search over the whole tree, fast enough to run on every keystroke.

use crate::sys;
use crate::tree::{DELETED, NodeId, ROOT, Tree};

/// Something below this folder matches.
pub const CONTAINS: u8 = 1;
/// The name itself matches.
pub const MATCH: u8 = 2;

pub struct Found {
    state: Vec<u8>,
    pub count: usize,
    /// Space held by the matches, counting nested ones once.
    pub bytes: u64,
    /// Largest matches first.
    pub top: Vec<NodeId>,
}

const TOP: usize = 200;

impl Found {
    pub fn state(&self, id: NodeId) -> u8 {
        self.state.get(id as usize).copied().unwrap_or(0)
    }

    /// Whether `id` or a folder around it matches.
    pub fn covers(&self, tree: &Tree, mut id: NodeId) -> bool {
        while id != ROOT {
            if self.state(id) == MATCH {
                return true;
            }
            id = tree.node(id).parent;
        }
        false
    }
}

fn fold(c: u16) -> u16 {
    match c {
        0x41..=0x5A => c + 32,
        0..=0x7F => c,
        _ => {
            let mut lower = char::from_u32(c as u32).into_iter().flat_map(char::to_lowercase);
            match (lower.next(), lower.next()) {
                (Some(l), None) => u16::try_from(l as u32).unwrap_or(c),
                _ => c,
            }
        }
    }
}

const STAR: u16 = b'*' as u16;
const ANY: u16 = b'?' as u16;

/// `*` stands for any run of characters and `?` for exactly one.
fn glob(pattern: &[u16], name: &[u16]) -> bool {
    let (mut p, mut n, mut star) = (0, 0, None);
    while n < name.len() {
        if p < pattern.len() && pattern[p] == STAR {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && (pattern[p] == ANY || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if let Some((sp, sn)) = star {
            p = sp + 1;
            n = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == STAR)
}

fn matches(term: &[u16], name: &[u16]) -> bool {
    if term.iter().any(|&c| c == STAR || c == ANY) {
        glob(term, name)
    } else {
        name.windows(term.len()).any(|w| w == term)
    }
}

/// Every space-separated word must match. `None` for an empty query.
pub fn search(tree: &Tree, query: &str) -> Option<Found> {
    let terms: Vec<Vec<u16>> = query.split_whitespace().map(|t| t.encode_utf16().map(fold).collect()).collect();
    if terms.is_empty() {
        return None;
    }
    let mut state = vec![0u8; tree.nodes.len()];
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 12);
    let chunk = state.len().div_ceil(workers).max(1);
    let mut hits: Vec<NodeId> = std::thread::scope(|s| {
        let jobs: Vec<_> = state
            .chunks_mut(chunk)
            .enumerate()
            .map(|(k, part)| {
                let terms = &terms;
                s.spawn(move || {
                    let (mut name, mut hits) = (Vec::new(), Vec::new());
                    for (i, slot) in part.iter_mut().enumerate() {
                        let id = (k * chunk + i) as NodeId;
                        if id == ROOT || tree.node(id).has(DELETED) {
                            continue;
                        }
                        name.clear();
                        sys::push_utf16(tree.name_units(id), &mut name);
                        name.iter_mut().for_each(|c| *c = fold(*c));
                        if terms.iter().all(|t| matches(t, &name)) {
                            *slot = MATCH;
                            hits.push(id);
                        }
                    }
                    hits
                })
            })
            .collect();
        jobs.into_iter().flat_map(|j| j.join().unwrap()).collect()
    });

    let mut found = Found { state, count: hits.len(), bytes: 0, top: Vec::new() };
    for &id in &hits {
        let mut nested = false;
        let mut at = id;
        while at != ROOT {
            at = tree.node(at).parent;
            let s = &mut found.state[at as usize];
            nested |= *s == MATCH;
            *s = (*s).max(CONTAINS);
        }
        if !nested {
            found.bytes += tree.node(id).size;
        }
    }
    hits.sort_unstable_by_key(|&i| (std::cmp::Reverse(tree.node(i).size), i));
    hits.truncate(TOP);
    found.top = hits;
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::test_path;
    use crate::tree::tests::add;

    #[test]
    fn wildcards() {
        let m = |t: &str, n: &str| {
            let f = |s: &str| s.encode_utf16().map(fold).collect::<Vec<_>>();
            matches(&f(t), &f(n))
        };
        assert!(m("ZIP", "Old.Zip") && m("*.zip", "a.b.zip") && m("a?c*", "abcdef") && m("ÉT", "été.txt"));
        assert!(!m("*.zip", "a.zipx") && !m("a?c", "ac") && !m("zipper", "zip"));
    }

    #[test]
    fn finds_and_sums_without_double_counting() {
        let mut t = Tree::new(&test_path(r"C:\"), false);
        let d = add(&mut t, ROOT, &[("cache", true, 0, 0), ("other", true, 0, 0), ("x.bin", false, 5, 0)]);
        add(&mut t, d, &[("cache.db", false, 70, 0), ("y", false, 30, 0)]);
        add(&mut t, d + 1, &[("my-cache.txt", false, 9, 0)]);
        t.finalize();
        let f = search(&t, "cache").unwrap();
        assert_eq!((f.count, f.bytes), (3, 109));
        assert_eq!(f.top[0], d);
        assert_eq!((f.state(d + 1), f.state(d + 2)), (CONTAINS, 0));
        let y = t.find_child(d, "y").unwrap();
        assert!(f.covers(&t, y) && f.state(y) == 0);
        assert_eq!(search(&t, "cache db").unwrap().count, 1);
        assert!(search(&t, "  ").is_none());
    }
}
