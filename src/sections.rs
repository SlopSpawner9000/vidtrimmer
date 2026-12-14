//! The list of marked sections that get joined into the exported file.

/// Sections shorter than this are ignored (seconds).
pub const MIN_LEN: f64 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Section {
    pub start: f64,
    pub end: f64,
}

impl Section {
    pub fn len(&self) -> f64 {
        self.end - self.start
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Snapshot {
    list: Vec<Section>,
    pending_in: Option<f64>,
}

#[derive(Default)]
pub struct Sections {
    list: Vec<Section>,
    pub pending_in: Option<f64>,
    pub selected: Option<usize>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

impl Sections {
    pub fn list(&self) -> &[Section] {
        &self.list
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn total_len(&self) -> f64 {
        self.list.iter().map(Section::len).sum()
    }

    /// Forget everything including undo history (new file opened).
    pub fn clear_all(&mut self) {
        *self = Self::default();
    }

    /// Remove all sections as one undoable step.
    pub fn clear_sections(&mut self) {
        if !self.list.is_empty() {
            self.checkpoint();
            self.list.clear();
            self.selected = None;
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot { list: self.list.clone(), pending_in: self.pending_in }
    }

    /// Call before any user-visible change.
    pub fn checkpoint(&mut self) {
        let snap = self.snapshot();
        if self.undo.last() != Some(&snap) {
            self.undo.push(snap);
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(snap) = self.undo.pop() else { return false };
        self.redo.push(self.snapshot());
        self.list = snap.list;
        self.pending_in = snap.pending_in;
        self.selected = None;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(snap) = self.redo.pop() else { return false };
        self.undo.push(self.snapshot());
        self.list = snap.list;
        self.pending_in = snap.pending_in;
        self.selected = None;
        true
    }

    pub fn mark_in(&mut self, t: f64) {
        self.checkpoint();
        self.pending_in = Some(t);
    }

    /// Close a section at `t`. Without a pending in point, the section starts at the end of the
    /// previous section (or 0), so pressing O repeatedly carves the video into consecutive parts.
    pub fn mark_out(&mut self, t: f64) -> bool {
        let start = match self.pending_in {
            Some(s) => s,
            None => self
                .list
                .iter()
                .filter(|s| s.end <= t)
                .map(|s| s.end)
                .fold(0.0, f64::max),
        };
        let (a, b) = if start <= t { (start, t) } else { (t, start) };
        if b - a < MIN_LEN {
            return false;
        }
        self.checkpoint();
        self.pending_in = None;
        self.insert(Section { start: a, end: b });
        true
    }

    /// Replace all sections with one covering the whole timeline (undoable).
    pub fn select_all(&mut self, duration: f64) -> bool {
        if duration < MIN_LEN {
            return false;
        }
        self.checkpoint();
        self.pending_in = None;
        self.list = vec![Section { start: 0.0, end: duration }];
        self.selected = Some(0);
        true
    }

    /// Insert and merge with anything overlapping or touching.
    fn insert(&mut self, mut new: Section) {
        let mut kept = Vec::with_capacity(self.list.len() + 1);
        for s in self.list.drain(..) {
            if s.end < new.start || s.start > new.end {
                kept.push(s);
            } else {
                new.start = new.start.min(s.start);
                new.end = new.end.max(s.end);
            }
        }
        kept.push(new);
        kept.sort_by(|a, b| a.start.total_cmp(&b.start));
        self.selected = kept.iter().position(|s| *s == new);
        self.list = kept;
    }

    pub fn remove(&mut self, idx: usize) {
        if idx < self.list.len() {
            self.checkpoint();
            self.list.remove(idx);
            self.selected = None;
        }
    }

    pub fn index_at(&self, t: f64) -> Option<usize> {
        self.list.iter().position(|s| t >= s.start && t <= s.end)
    }

    /// Move one edge of a section, clamped between its neighbours and the media bounds.
    /// Callers should `checkpoint()` once when a drag starts.
    pub fn set_edge(&mut self, idx: usize, is_start: bool, t: f64, duration: f64) {
        let lo = if idx > 0 { self.list[idx - 1].end } else { 0.0 };
        let hi = self.list.get(idx + 1).map(|s| s.start).unwrap_or(duration);
        let s = &mut self.list[idx];
        if is_start {
            s.start = t.clamp(lo, s.end - MIN_LEN);
        } else {
            s.end = t.clamp(s.start + MIN_LEN, hi);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_out_and_merge() {
        let mut s = Sections::default();
        s.mark_in(1.0);
        assert!(s.mark_out(3.0));
        s.mark_in(5.0);
        assert!(s.mark_out(7.0));
        assert_eq!(s.list().len(), 2);
        // overlapping section merges both
        s.mark_in(2.0);
        assert!(s.mark_out(6.0));
        assert_eq!(s.list(), &[Section { start: 1.0, end: 7.0 }]);
        assert!(s.undo());
        assert_eq!(s.list().len(), 2);
    }

    #[test]
    fn out_without_in_continues_from_previous() {
        let mut s = Sections::default();
        assert!(s.mark_out(2.0));
        assert!(s.mark_out(5.0));
        // touching sections merge into one
        assert_eq!(s.list(), &[Section { start: 0.0, end: 5.0 }]);
    }

    #[test]
    fn reversed_marks_are_swapped() {
        let mut s = Sections::default();
        s.mark_in(4.0);
        assert!(s.mark_out(2.0));
        assert_eq!(s.list(), &[Section { start: 2.0, end: 4.0 }]);
    }

    #[test]
    fn select_all_replaces_and_undoes() {
        let mut s = Sections::default();
        s.mark_in(1.0);
        assert!(s.mark_out(3.0));
        assert!(s.select_all(10.0));
        assert_eq!(s.list(), &[Section { start: 0.0, end: 10.0 }]);
        assert!(s.undo());
        assert_eq!(s.list(), &[Section { start: 1.0, end: 3.0 }]);
        assert!(!s.select_all(0.0));
    }
}
