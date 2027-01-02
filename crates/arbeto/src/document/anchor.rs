//! Track whole records through explicit edits without indexing every record twice.

use super::{Document, DocumentChange, RegionView, Shared};

/// A reference to one retained record in one document revision.
///
/// Advance it through each successful edit with [`Self::advance`]. Keeping
/// this step explicit lets the host update just the anchors it needs.
/// The document stores no anchor list or edit history.
///
/// ```rust
/// use arbeto::{Document, Grammar, Span};
/// let grammar = Grammar::compile("rule word = [a-z]+")?;
/// let mut doc = Document::new(grammar.parser(), "word");
/// doc.update(0, "oak|elm", &[Span::new(0, 3), Span::new(4, 7)])?;
/// let elm = doc.anchor_region(1).unwrap();
/// let change = doc.splice_regions(1, 0..0, Span::new(0, 0), "ash|", &[Span::new(0, 3)])?;
/// let elm = elm.advance(&change).unwrap();
/// assert_eq!(elm.index(), 2);
/// assert_eq!(doc.resolve(&elm).unwrap().root().span(), Span::new(8, 11));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug)]
pub struct RegionAnchor {
    identity: Shared<()>,
    revision: u64,
    index: usize,
}

impl RegionAnchor {
    /// Region index in [`Self::revision`].
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Revision in which this anchor can be resolved.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Follow a retained region in constant time. Returns `None` for another
    /// document, a skipped or repeated revision, or a replaced region.
    ///
    /// [`Document::splice_regions`] retires every selected region, even if
    /// the replacement has identical text. [`Document::replace_region`]
    /// keeps the anchor on an identical edit. A full [`Document::update`]
    /// or [`Document::load_with`] invalidates all anchors. Equal text alone
    /// cannot tell which of two identical declarations was deleted.
    #[must_use]
    pub fn advance(mut self, change: &DocumentChange) -> Option<Self> {
        if self.revision.checked_add(1)? != change.revision
            || !Shared::ptr_eq(&self.identity, change.identity.as_ref()?)
            || change.replaced.contains(&self.index)
        {
            return None;
        }
        if self.index >= change.replaced.end {
            self.index = change
                .parsed
                .end
                .checked_add(self.index - change.replaced.end)?;
        }
        self.revision = change.revision;
        Some(self)
    }
}

impl<'g> Document<'_, 'g> {
    /// Anchor a current region by index. The first anchor allocates one
    /// shared identity for this document. No per-record storage is needed.
    pub fn anchor_region(&mut self, index: usize) -> Option<RegionAnchor> {
        if index >= self.regions.len() {
            return None;
        }
        Some(RegionAnchor {
            identity: self.identity.get_or_insert_with(|| Shared::new(())).clone(),
            revision: self.revision,
            index,
        })
    }

    /// Look up an anchor in logarithmic time. Stale anchors and anchors
    /// from other documents return `None`, even if their indices are valid.
    #[must_use]
    pub fn resolve(&self, anchor: &RegionAnchor) -> Option<RegionView<'_, 'g>> {
        if self.revision != anchor.revision
            || !Shared::ptr_eq(self.identity.as_ref()?, &anchor.identity)
        {
            return None;
        }
        self.region(anchor.index)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Document, Grammar, Span};

    #[test]
    fn anchors_follow_explicit_edits_even_when_the_records_are_identical() {
        let grammar = Grammar::compile("rule row = [a-z]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "row");
        let spans = [Span::new(0, 1), Span::new(2, 3)];
        doc.update(0, "x|x", &spans).unwrap();
        assert!(doc.anchor_region(2).is_none());
        let first = doc.anchor_region(0).unwrap();
        let second = doc.anchor_region(1).unwrap();
        let delete = doc
            .splice_regions(1, 0..1, Span::new(0, 2), "", &[])
            .unwrap();
        assert!(first.advance(&delete).is_none());
        assert!(doc.resolve(&second).is_none());
        let kept = second.clone().advance(&delete).unwrap();
        assert_eq!(kept.index(), 0);
        assert_eq!(kept.revision(), 2);
        assert!(kept.clone().advance(&delete).is_none());
        let gap = doc
            .splice_regions(2, 0..0, Span::new(0, 0), "//", &[])
            .unwrap();
        assert!(second.advance(&gap).is_none());
        let kept = kept.advance(&gap).unwrap();
        assert_eq!(doc.resolve(&kept).unwrap().root().span(), Span::new(2, 3));
        let kept = kept
            .advance(&doc.replace_region(3, 0, "x").unwrap())
            .unwrap();
        assert!(doc.replace_region(3, 0, "y").is_err());
        assert!(doc.resolve(&kept).is_some());
        let same = doc
            .splice_regions(4, 0..1, Span::new(2, 3), "x", &spans[..1])
            .unwrap();
        assert!(kept.advance(&same).is_none());
        let new = doc.anchor_region(0).unwrap();
        assert!(
            new.advance(&doc.replace_region(5, 0, "y").unwrap())
                .is_none()
        );
    }

    #[test]
    fn unrelated_documents_and_snapshots_do_not_imply_identity() {
        let grammar = Grammar::compile("rule row = [a-z]+").unwrap();
        let mut left = Document::new(grammar.parser(), "row");
        let mut right = Document::new(grammar.parser(), "row");
        let spans = [Span::new(0, 1)];
        left.update(0, "x", &spans).unwrap();
        right.update(0, "x", &spans).unwrap();
        let anchor = left.anchor_region(0).unwrap();
        let other = right.anchor_region(0).unwrap();
        assert!(right.resolve(&anchor).is_none());
        let edit = right.replace_region(1, 0, "x").unwrap();
        assert!(anchor.clone().advance(&edit).is_none());
        let other = other.advance(&edit).unwrap();
        assert!(
            anchor
                .advance(&left.update(1, "x", &spans).unwrap())
                .is_none()
        );
        let reload = right.load_with(2, "x", &spans, 1, |_| {}).unwrap();
        assert!(other.advance(&reload).is_none());
    }
}
