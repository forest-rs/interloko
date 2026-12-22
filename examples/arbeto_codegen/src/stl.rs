//! A lazy reader for one ASCII STL solid. Names are line-oriented, while
//! facets can span arbitrary ASCII whitespace. The generated grammar finds
//! the end of each facet, so callers need no index or pre-split input.
//!
//! ```
//! use arbeto_codegen_example::stl::Solid;
//! let input = b"solid part 42
//!     facet normal 0 0 1
//!         outer loop
//!             vertex 0 0 0
//!             vertex 1 0 0
//!             vertex 0 1 0
//!         endloop
//!     endfacet
//! endsolid part 42";
//! let solid = Solid::read(input, Default::default()).unwrap();
//! let mut facets = solid.facets();
//! assert_eq!(facets.next().unwrap().unwrap().vertices[1], [1., 0., 0.]);
//! assert!(facets.next().is_none()); // Also validates the trailer.
//! ```

use super::{Coordinates, facet};
use arbeto::{Grammar, ParseExplanation, ReduceError, Span};
use core::{fmt, iter::FusedIterator};

/// Admission limits, checked before reading a file or its next facet.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum size of the input, including header and trailer.
    pub bytes: usize,
    /// Maximum number of triangles.
    pub facets: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 1 << 30,
            facets: 20_000_000,
        }
    }
}

/// A triangle in file order. No winding or normal repair is attempted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Facet {
    /// The normal as supplied.
    pub normal: [f32; 3],
    /// Three XYZ positions.
    pub vertices: [[f32; 3]; 3],
}

/// A single coordinate rejected by the numeric reducer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoordinateError {
    /// Zero-based position among the normal and three XYZ triples.
    pub index: usize,
    /// Whether conversion failed or the result was non-finite.
    pub reason: &'static str,
}

impl fmt::Display for CoordinateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let axis = ["X", "Y", "Z"][self.index % 3];
        write!(f, "{} on axis {axis} of ", self.reason)?;
        match self.index / 3 {
            0 => f.write_str("the normal"),
            n => write!(f, "vertex {n}"),
        }
    }
}

impl core::error::Error for CoordinateError {}

/// A failure in the original input.
#[derive(Debug)]
pub struct Error {
    /// Absolute byte range.
    pub span: Span,
    /// Zero-based triangle index for errors inside a record.
    pub facet: Option<usize>,
    /// Reason the reader stopped.
    pub problem: Problem,
}

/// File structure and record errors.
#[derive(Debug)]
pub enum Problem {
    /// File or record admission failed.
    Limit(&'static str),
    /// Unexpected header, trailer or record boundary.
    Expected(&'static str),
    /// The grammar rejected this facet. A diagnostic replay supplies its context.
    Syntax(ParseExplanation<'static>),
    /// A complete word was present but failed numeric validation.
    Coordinate(CoordinateError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(index) = self.facet {
            write!(f, "facet {} at ", index + 1)?;
        }
        write!(f, "bytes {}..{}, ", self.span.start, self.span.end)?;
        match &self.problem {
            Problem::Coordinate(e) => e.fmt(f),
            Problem::Expected(what) => write!(f, "expected {what}"),
            Problem::Limit(which) => write!(f, "{which} limit exceeded"),
            Problem::Syntax(report) => report.error.fmt(f),
        }
    }
}

impl core::error::Error for Error {}

/// A borrowed, UTF-8 checked file with a validated header.
///
/// The reader accepts a single ASCII solid. A closing name may be
/// omitted, but must match the opening name when present. Binary STL
/// and mesh validation are outside this example.
#[derive(Clone, Copy, Debug)]
pub struct Solid<'a> {
    name: &'a str,
    body: &'a str,
    size: usize,
    limit: usize,
}

impl<'a> Solid<'a> {
    /// Check the byte limit, UTF-8 and first line. Decode facets on demand.
    pub fn read(bytes: &'a [u8], limits: Limits) -> Result<Self, Error> {
        if bytes.len() > limits.bytes {
            return Err(file(limits.bytes, limits.bytes, Problem::Limit("byte")));
        }
        let text = core::str::from_utf8(bytes).map_err(|e| {
            let at = e.valid_up_to();
            file(
                at,
                at + e.error_len().unwrap_or(bytes.len() - at),
                Problem::Expected("ASCII text"),
            )
        })?;
        let text = text.trim_ascii_start();
        let start = bytes.len() - text.len();
        let (header, body) = line(text);
        let name = name_after(header, "solid").ok_or_else(|| {
            file(
                start,
                start + header.len(),
                Problem::Expected("solid and an optional name"),
            )
        })?;
        Ok(Self {
            name,
            body,
            size: bytes.len(),
            limit: limits.facets,
        })
    }

    /// Trimmed name, empty for an anonymous solid.
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// Decode a facet per call with fixed scratch storage. Drain the iterator
    /// to validate the closing name and trailing input. The first error ends it.
    pub fn facets(&self) -> impl FusedIterator<Item = Result<Facet, Error>> + 'a {
        let Self {
            name,
            body,
            size,
            limit,
        } = *self;
        let mut pending = Some(body.trim_ascii_start());
        let mut index = 0;
        core::iter::from_fn(move || {
            let mut rest = pending.take()?;
            let start = size - rest.len();
            if rest.starts_with("endsolid") {
                let (trailer, tail) = line(rest);
                if !matches!(name_after(trailer, "endsolid"), Some(n) if n.is_empty() || n == name)
                {
                    return Some(Err(file(
                        start,
                        start + trailer.len(),
                        Problem::Expected("matching endsolid name"),
                    )));
                }
                let tail = tail.trim_ascii_start();
                if !tail.is_empty() {
                    return Some(Err(file(
                        size - tail.len(),
                        size,
                        Problem::Expected("end of file"),
                    )));
                }
                return None;
            }
            if !rest.starts_with("facet") {
                return Some(Err(file(
                    start,
                    start,
                    Problem::Expected("facet or endsolid"),
                )));
            }
            if index >= limit {
                return Some(Err(Error {
                    span: Span::new(start, start + 5),
                    facet: Some(index),
                    problem: Problem::Limit("facet"),
                }));
            }
            let mut output = Coordinates::default();
            if let Err(err) = facet::reduce_prefix(&mut rest, start, &mut output) {
                return Some(Err(diagnose(rest, start, index, err)));
            }
            pending = Some(rest);
            index += 1;
            let [nx, ny, nz, ax, ay, az, bx, by, bz, cx, cy, cz] = output.values;
            Some(Ok(Facet {
                normal: [nx, ny, nz],
                vertices: [[ax, ay, az], [bx, by, bz], [cx, cy, cz]],
            }))
        })
        .fuse()
    }
}

fn file(start: usize, end: usize, problem: Problem) -> Error {
    Error {
        span: Span::new(start, end),
        facet: None,
        problem,
    }
}

fn line(text: &str) -> (&str, &str) {
    text.split_at(text.find(['\n', '\r']).unwrap_or(text.len()))
}

fn name_after<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let tail = line.strip_prefix(keyword)?;
    if !tail.is_empty() && !tail.as_bytes()[0].is_ascii_whitespace() {
        return None;
    }
    let name = tail.trim_ascii();
    name.bytes()
        .all(|b| b == b' ' || b.is_ascii_graphic())
        .then_some(name)
}

#[cold]
fn diagnose(text: &str, start: usize, index: usize, err: ReduceError<CoordinateError>) -> Error {
    let (span, problem) = match err {
        ReduceError::Output { span, error } => (span, Problem::Coordinate(error)),
        ReduceError::WorkLimit { offset } => (Span::new(offset, offset), Problem::Limit("work")),
        ReduceError::NoMatch { offset } => {
            let grammar = Grammar::compile(include_str!("../facet.arbeto")).unwrap();
            match grammar.parser().explain("facet", text, start) {
                Some(report) => (report.error.span, Problem::Syntax(report)),
                None => (Span::new(offset, offset), Problem::Expected("facet")),
            }
        }
        _ => unreachable!("the generated nonrecursive parser uses offsets within one file"),
    };
    Error {
        span,
        facet: Some(index),
        problem,
    }
}

#[cfg(test)]
mod tests;
