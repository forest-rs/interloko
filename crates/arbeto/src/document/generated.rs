//! Bridge emitted parsers to the same region storage as interpreted documents.

use super::{Document, DocumentChange, DocumentError, Region, SubtreeIndex};
use crate::{Grammar, Parse, ReduceError};
use alloc::boxed::Box;
use core::convert::Infallible;

/// Implemented by an emitted parser for one fixed rule.
pub trait RegionParser: Send + Sync + core::panic::UnwindSafe + core::panic::RefUnwindSafe {
    /// Parse a complete record with absolute error offsets.
    fn region<'s>(
        &mut self,
        source: &'s str,
        offset: usize,
    ) -> Result<Parse<'static, 's>, ReduceError<Infallible>>;
    /// Supply the winning tree once, only after successful recognition.
    fn replace(
        &mut self,
        source: &str,
        offset: usize,
        store: &mut dyn FnMut(&Parse<'static, '_>),
    ) -> Result<(), ReduceError<Infallible>>;
    /// Discard parser scratch while keeping its limits.
    fn release(&mut self);
}

/// The generated language owns both the grammar and the choice of entry rule.
pub fn document<'a>(
    grammar: &'a Grammar<'static>,
    root: &'static str,
    parser: impl RegionParser + 'static,
) -> Document<'a, 'static> {
    let mut doc = Document::new(grammar.parser(), root);
    doc.generated = Some(Box::new(parser));
    doc
}

impl<'g> Document<'_, 'g> {
    pub(super) fn replace_generated(
        &mut self,
        revision: u64,
        index: usize,
        len: usize,
        text: &str,
    ) -> Result<DocumentChange, DocumentError> {
        let change = self.begin_change(revision, index..index + 1, 1);
        let start = self.positions.end(index) - len;
        let resize = self
            .positions
            .prepare_resize(index, len, text.len())
            .ok_or(DocumentError::OffsetOverflow)?;
        let target = &mut self.regions[index];
        let engine = self.generated.as_mut().unwrap();
        // The parser lends scratch only after a complete match. Keep
        // the current text, tree and coordinates intact until then.
        let result = engine.replace(text, start, &mut |parsed| {
            target.tree.overwrite(parsed);
            target.metrics = parsed.metrics;
            target.errors.clear();
        });
        match result {
            Ok(()) => {}
            Err(error) if error.is_mismatch() => {
                *target = Region::from_parse(
                    self.parser.inspect(self.rule, text, 0),
                    SubtreeIndex::default(),
                );
            }
            Err(error) => return Err(DocumentError::Generated(error)),
        }
        resize();
        Ok(self.finish_change(change))
    }

    // Generated errors use file coordinates. Successful entries only
    // carry widths. Interpret mismatches locally for movable diagnostics.
    pub(super) fn generate(
        &mut self,
        text: &str,
        start: usize,
    ) -> Result<Region<'g>, DocumentError> {
        let parse = match self.generated.as_mut().unwrap().region(text, start) {
            Ok(mut parse) => {
                parse.recovery.limit = usize::MAX;
                parse
            }
            Err(error) if error.is_mismatch() => self.parser.inspect(self.rule, text, 0),
            Err(error) => return Err(DocumentError::Generated(error)),
        };
        Ok(Region::from_parse(parse, SubtreeIndex::default()))
    }
}
