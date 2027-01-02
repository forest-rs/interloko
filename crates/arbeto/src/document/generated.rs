//! Bridge emitted parsers to the same region storage as interpreted documents.

use super::{Document, DocumentError, Record};
use crate::{Grammar, Parse, ReduceError};
use alloc::boxed::Box;
use core::convert::Infallible;

/// Implemented by an emitted parser for one fixed rule.
pub trait RegionParser: Send + Sync + core::panic::UnwindSafe + core::panic::RefUnwindSafe {
    /// Preserve the selected root and limits with independent scratch.
    fn fresh(&self) -> Box<dyn RegionParser>;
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
    recovery_limit: Option<usize>,
) -> Document<'a, 'static> {
    let mut doc = if let Some(limit) = recovery_limit {
        let mut parser = grammar.parser();
        parser.set_recovery_limit(limit);
        Document::recovering(parser, root)
    } else {
        Document::new(grammar.parser(), root)
    };
    doc.generated = Some(Box::new(parser));
    doc
}

fn mismatch<'g, 's>(
    mode: super::Mode,
    parser: &mut crate::Parser<'_, 'g>,
    rule: &'g str,
    text: &'s str,
) -> Parse<'g, 's> {
    match mode {
        super::Mode::Recover => {
            let mut parsed = parser.parse_recovering(rule, text, 0);
            parsed.recovery.editing_root = Some(rule);
            parsed
        }
        super::Mode::Inspect => parser.inspect(rule, text, 0),
        super::Mode::Subtrees(_) => unreachable!("generated records have no subtree index"),
    }
}

pub(super) fn replace<'g>(
    mode: super::Mode,
    engine: &mut dyn RegionParser,
    parser: &mut crate::Parser<'_, 'g>,
    rule: &'g str,
    target: &mut Record<'g>,
    edit: &super::Replacement<'_>,
) -> Result<Option<super::SyntaxChange>, DocumentError> {
    let mut difference = None;
    let text = edit.text;
    // The parser lends scratch only after a complete match. Keep
    // the current text, tree and coordinates intact until then.
    let result = engine.replace(text, edit.start, &mut |parsed| {
        difference = edit.difference(target.root(), parsed.root());
        target.tree.overwrite(parsed);
        target.metrics = parsed.metrics;
        target.details = None;
    });
    match result {
        Ok(()) => {}
        Err(error) if error.is_mismatch() => {
            let next = Record::from_parse(mismatch(mode, parser, rule, text), None);
            difference = edit.difference(target.root(), next.root());
            *target = next;
        }
        Err(error) => return Err(DocumentError::Generated(error)),
    }
    Ok(difference)
}

impl<'g> Document<'_, 'g> {
    // Generated errors use file coordinates. Successful entries only
    // carry widths. Interpret mismatches locally for movable diagnostics.
    pub(super) fn generate(
        &mut self,
        text: &str,
        start: usize,
    ) -> Result<Record<'g>, DocumentError> {
        let parse = match self.generated.as_mut().unwrap().region(text, start) {
            Ok(mut parse) => {
                parse.recovery.limit = usize::MAX;
                parse
            }
            Err(error) if error.is_mismatch() => {
                mismatch(self.mode, &mut self.parser, self.rule, text)
            }
            Err(error) => return Err(DocumentError::Generated(error)),
        };
        Ok(Record::from_parse(parse, None))
    }
}
