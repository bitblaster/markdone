//! Location history for View → Previous / Next Location (Alt+← / Alt+→): the places the
//! caret jumped away from, across documents, as a browser's back / forward lists.
//!
//! Only jumps are recorded (table of contents, links, footnotes, search, mouse clicks,
//! switching document): the shell calls [`NavHistory::record`] with where the caret was
//! just before. Typing and keyboard moves are never recorded. The history lives in
//! memory only and is lost on quit.

use std::path::{Path, PathBuf};

/// At most this many places are kept on each side.
const MAX_ENTRIES: usize = 200;

/// A place in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// The tab holding the document (ids are never reused).
    pub tab: u64,
    /// The document's file when recorded (updated if its tab closes): how a closed
    /// document is found again. `None` for an untitled document.
    pub path: Option<PathBuf>,
    /// Caret byte offset.
    pub offset: usize,
    /// The caret's line (what "the same place" compares).
    pub line: usize,
}

impl Location {
    /// The same document and line as `other`.
    fn same_place(&self, other: &Location) -> bool {
        self.tab == other.tab && self.line == other.line
    }
}

/// The back and forward lists.
#[derive(Debug, Default)]
pub struct NavHistory {
    back: Vec<Location>,
    forward: Vec<Location>,
}

impl NavHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// The caret jumps away from `from`: remember it for Previous Location. A new jump
    /// forgets the places ahead, as in a browser.
    pub fn record(&mut self, from: Location) {
        self.forward.clear();
        push(&mut self.back, from);
    }

    /// The place Previous Location goes to from `current`, taken off the back list
    /// (skipping entries that are `current` itself). The caller pushes `current` with
    /// [`NavHistory::arrived_back`] once the jump succeeded.
    pub fn take_back(&mut self, current: &Location) -> Option<Location> {
        take(&mut self.back, current)
    }

    /// The place Next Location goes to from `current` (see [`NavHistory::take_back`]).
    pub fn take_forward(&mut self, current: &Location) -> Option<Location> {
        take(&mut self.forward, current)
    }

    /// Previous Location left `from`: Next Location returns to it.
    pub fn arrived_back(&mut self, from: Location) {
        push(&mut self.forward, from);
    }

    /// Next Location left `from`: Previous Location returns to it.
    pub fn arrived_forward(&mut self, from: Location) {
        push(&mut self.back, from);
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Tab `tab` closes, its document at `path` (`None`: untitled): its places now find
    /// the document by that path; an untitled one cannot come back, so its places go.
    pub fn tab_closed(&mut self, tab: u64, path: Option<&Path>) {
        for list in [&mut self.back, &mut self.forward] {
            match path {
                Some(path) => list
                    .iter_mut()
                    .filter(|l| l.tab == tab)
                    .for_each(|l| l.path = Some(path.to_path_buf())),
                None => list.retain(|l| l.tab != tab),
            }
            dedup(list);
        }
    }
}

fn push(list: &mut Vec<Location>, loc: Location) {
    if let Some(last) = list.last_mut()
        && last.same_place(&loc)
    {
        *last = loc;
        return;
    }
    list.push(loc);
    if list.len() > MAX_ENTRIES {
        list.remove(0);
    }
}

fn take(list: &mut Vec<Location>, current: &Location) -> Option<Location> {
    while let Some(loc) = list.pop() {
        if !loc.same_place(current) {
            return Some(loc);
        }
    }
    None
}

/// Merge neighbours that became the same place (after entries between them went).
fn dedup(list: &mut Vec<Location>) {
    list.dedup_by(|b, a| a.same_place(b));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(tab: u64, line: usize) -> Location {
        Location {
            tab,
            path: Some(PathBuf::from(format!("/doc{tab}.md"))),
            offset: line * 10,
            line,
        }
    }

    #[test]
    fn back_and_forward_walk_the_jumps() {
        let mut h = NavHistory::new();
        h.record(at(1, 0)); // 1:0 → 1:50
        h.record(at(1, 50)); // 1:50 → 2:3
        let here = at(2, 3);
        let back = h.take_back(&here).unwrap();
        assert_eq!(back, at(1, 50));
        h.arrived_back(here.clone());
        let back = h.take_back(&back).unwrap();
        assert_eq!(back, at(1, 0));
        h.arrived_back(at(1, 50));
        assert!(!h.can_go_back());
        assert_eq!(h.take_forward(&back), Some(at(1, 50)));
        h.arrived_forward(back);
        assert_eq!(h.take_forward(&at(1, 50)), Some(here));
    }

    #[test]
    fn a_new_jump_forgets_the_places_ahead() {
        let mut h = NavHistory::new();
        h.record(at(1, 0));
        let back = h.take_back(&at(1, 40)).unwrap();
        h.arrived_back(at(1, 40));
        assert!(h.can_go_forward());
        h.record(back);
        assert!(!h.can_go_forward());
    }

    #[test]
    fn the_same_place_is_kept_once_and_skipped_when_current() {
        let mut h = NavHistory::new();
        h.record(at(1, 5));
        h.record(at(1, 5));
        assert_eq!(h.back.len(), 1);
        h.record(at(1, 30));
        // Already at 1:30: going back lands on 1:5.
        assert_eq!(h.take_back(&at(1, 30)), Some(at(1, 5)));
    }

    #[test]
    fn closing_a_tab_keeps_its_file_places_and_drops_untitled_ones() {
        let mut h = NavHistory::new();
        h.record(at(1, 0));
        h.record(at(2, 0));
        h.record(at(1, 9));
        h.tab_closed(1, Some(Path::new("/renamed.md")));
        assert!(
            h.back
                .iter()
                .filter(|l| l.tab == 1)
                .all(|l| l.path.as_deref() == Some(Path::new("/renamed.md")))
        );
        h.record(at(3, 0));
        h.tab_closed(2, None);
        assert_eq!(h.back.iter().filter(|l| l.tab == 2).count(), 0);
        assert_eq!(h.back.len(), 3);
    }

    #[test]
    fn the_lists_are_bounded() {
        let mut h = NavHistory::new();
        for line in 0..MAX_ENTRIES + 10 {
            h.record(at(1, line));
        }
        assert_eq!(h.back.len(), MAX_ENTRIES);
        assert_eq!(h.back[0].line, 10);
    }
}
