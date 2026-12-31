//! Build the initial document directly into weighted pages.

use super::{Document, DocumentChange, DocumentError, Pages, Row, Span};

struct Part<'g> {
    pages: Pages<'g>,
    bytes: usize,
    nodes: usize,
}

impl<'g> Document<'_, 'g> {
    // Measure a page as we fill it. The first gap starts at the end of
    // the preceding batch so a join never has to rebase individual rows.
    fn build_part(
        &mut self,
        source: &str,
        spans: &[Span],
        mut previous: usize,
    ) -> Result<Part<'g>, DocumentError> {
        let mut spans = spans.iter();
        let mut bytes = 0;
        let mut nodes = 0;
        let pages = Pages::build(spans.len(), &mut || {
            let span = spans.next().unwrap();
            let text = &source[span.start..span.end];
            let region = self.parse_record(text, span.start)?;
            bytes += text.len();
            nodes += region.root().subtree_len();
            let width = span.end - previous;
            previous = span.end;
            Ok::<_, DocumentError>(Row { width, region })
        })?;
        Ok(Part {
            pages,
            bytes,
            nodes,
        })
    }

    pub(super) fn load_snapshot(
        &mut self,
        revision: u64,
        source: &str,
        spans: &[Span],
    ) -> Result<DocumentChange, DocumentError> {
        let part = self.build_part(source, spans, 0)?;
        Ok(self.install(revision, source.len(), part))
    }

    fn install(&mut self, revision: u64, source_len: usize, part: Part<'g>) -> DocumentChange {
        let Part {
            pages,
            bytes,
            nodes,
        } = part;
        let replaced = 0..self.regions.len();
        self.regions = pages;
        self.revision = revision;
        self.source_len = source_len;
        self.bytes = bytes;
        self.nodes = nodes;
        DocumentChange {
            revision,
            replaced,
            parsed: 0..self.regions.len(),
            parsed_bytes: bytes,
            reused_bytes: 0,
            reused_nodes: 0,
            reused_subtrees: 0,
        }
    }
}
