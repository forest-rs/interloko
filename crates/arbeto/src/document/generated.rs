//! Bridge emitted parsers to the same region storage as interpreted documents.

use super::{Document, DocumentError, Region, SubtreeIndex};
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
            Err(ReduceError::NoMatch { .. }) => self.parser.inspect(self.rule, text, 0),
            Err(error) => return Err(DocumentError::Generated(error)),
        };
        Ok(Region::from_parse(parse, SubtreeIndex::default()))
    }
}
