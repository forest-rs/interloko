//! Diagnostic presentation adapters for Interloko tools.
//!
//! `interloko_compiler` emits structured diagnostic facts. This crate owns the
//! presentation step that turns those facts into user-facing text through
//! MessageFormat catalogs.

use std::error::Error;
use std::fmt;

use interloko_compiler::diagnostic::{Diagnostic, DiagnosticArgValue, DiagnosticCode};
use message_format::compiler::CompileOptions;
use message_format::runtime::{FormatError, Value};
use message_format::{Catalog, MessageFormatter};
use message_format_resource_toml::parse_resource_toml;

/// Built-in English diagnostic catalog source.
pub const ENGLISH_CATALOG_TOML: &str = include_str!("../diagnostics/en.mf2.toml");

/// Built-in pseudo-localized diagnostic catalog source.
pub const PSEUDO_CATALOG_TOML: &str = include_str!("../diagnostics/pseudo.mf2.toml");

/// A compiled MessageFormat diagnostic catalog.
#[derive(Clone, Debug)]
pub struct DiagnosticCatalog {
    catalog: Catalog,
}

impl DiagnosticCatalog {
    /// Compiles the built-in English diagnostic catalog.
    pub fn english() -> Result<Self, DiagnosticCatalogError> {
        Self::from_toml_source("interloko-diagnostics/en", ENGLISH_CATALOG_TOML)
    }

    /// Compiles the built-in pseudo-localized diagnostic catalog.
    pub fn pseudo() -> Result<Self, DiagnosticCatalogError> {
        Self::from_toml_source("interloko-diagnostics/pseudo", PSEUDO_CATALOG_TOML)
    }

    /// Compiles a diagnostic catalog from a MessageFormat resource TOML source.
    ///
    /// Message IDs should match [`DiagnosticCode::as_str`].
    pub fn from_toml_source(
        name: impl Into<String>,
        source: &str,
    ) -> Result<Self, DiagnosticCatalogError> {
        let name = name.into();
        let input = parse_resource_toml(&name, source)
            .map_err(|err| DiagnosticCatalogError::ResourceToml(format!("{name}: {err}")))?;
        let (catalog, _source_map) = Catalog::compile_resources(
            [input],
            CompileOptions {
                // Keep CLI output and corpus comparisons free of implicit controls.
                default_bidi_isolation: false,
                ..CompileOptions::default()
            },
        )
        .map_err(|err| DiagnosticCatalogError::Compile(err.to_string()))?;
        Ok(Self { catalog })
    }

    /// Returns true when this catalog contains a message for `code`.
    #[must_use]
    pub fn contains(&self, code: DiagnosticCode) -> bool {
        self.catalog.resolve(code.as_str()).is_ok()
    }

    /// Creates a reusable formatter borrowing this catalog.
    ///
    /// English and pseudo-English use English number and plural rules. The same
    /// rules apply to TOML overrides, which carry no locale information.
    pub fn renderer(&self) -> Result<DiagnosticRenderer<'_>, DiagnosticCatalogError> {
        let locale = "en".parse().expect("valid English locale");
        let formatter = self
            .catalog
            .formatter_for_locale(&locale)
            .map_err(|error| DiagnosticCatalogError::Formatter(error.to_string()))?;
        Ok(DiagnosticRenderer { formatter })
    }
}

/// Reusable MessageFormat state for one diagnostic catalog.
///
/// Create one with [`DiagnosticCatalog::renderer`] and reuse it for a batch.
#[derive(Debug)]
pub struct DiagnosticRenderer<'a> {
    formatter: MessageFormatter<'a>,
}

impl DiagnosticRenderer<'_> {
    /// Renders a diagnostic, discarding partial text on any formatting error.
    pub fn render(&mut self, diagnostic: &Diagnostic) -> Result<String, DiagnosticRenderError> {
        let code = diagnostic.code;
        let args = diagnostic
            .args
            .iter()
            .map(|arg| (arg.name.as_str(), diagnostic_value(&arg.value)));
        self.formatter
            .format_named_strict(code.as_str(), args)
            .map_err(|error| match error {
                FormatError::UnknownMessageId(_) => {
                    DiagnosticRenderError::MissingCatalogEntry { code }
                }
                FormatError::MissingArg(name) => {
                    DiagnosticRenderError::MissingArgument { code, name }
                }
                error => DiagnosticRenderError::Format {
                    code,
                    message: error.to_string(),
                },
            })
    }
}

fn diagnostic_value(value: &DiagnosticArgValue) -> Value<'_> {
    match value {
        DiagnosticArgValue::Text(value) | DiagnosticArgValue::Id(value) => value.as_str().into(),
        DiagnosticArgValue::Number(value) => (*value).into(),
        // MF2 integers are signed. Preserve larger offsets as exact decimal text.
        DiagnosticArgValue::Unsigned(value) => i64::try_from(*value)
            .map(Value::Int)
            .unwrap_or_else(|_| value.to_string().into()),
    }
}

/// Error returned when loading or initializing a diagnostic catalog fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticCatalogError {
    /// The resource TOML adapter rejected the catalog source.
    ResourceToml(String),
    /// MessageFormat compilation rejected the catalog source.
    Compile(String),
    /// The formatter could not initialize its locale data.
    Formatter(String),
}

impl fmt::Display for DiagnosticCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResourceToml(message) => {
                write!(formatter, "diagnostic catalog resource error: {message}")
            }
            Self::Formatter(message) => write!(formatter, "diagnostic formatter error: {message}"),
            Self::Compile(message) => {
                write!(formatter, "diagnostic catalog compile error: {message}")
            }
        }
    }
}

impl Error for DiagnosticCatalogError {}

/// Error returned when catalog-backed diagnostic rendering fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticRenderError {
    /// The selected catalog does not define the diagnostic code.
    MissingCatalogEntry {
        /// Missing diagnostic code.
        code: DiagnosticCode,
    },
    /// A message requires an argument absent from the diagnostic.
    MissingArgument {
        /// Diagnostic being rendered.
        code: DiagnosticCode,
        /// Missing MF2 variable name.
        name: String,
    },
    /// MessageFormat could not format the message.
    Format {
        /// Diagnostic being rendered.
        code: DiagnosticCode,
        /// MessageFormat error description.
        message: String,
    },
}

impl fmt::Display for DiagnosticRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCatalogEntry { code } => {
                write!(formatter, "diagnostic catalog is missing `{code}`")
            }
            Self::MissingArgument { code, name } => {
                write!(
                    formatter,
                    "diagnostic `{code}` is missing argument `{name}`"
                )
            }
            Self::Format { code, message } => {
                write!(formatter, "failed to format diagnostic `{code}`: {message}")
            }
        }
    }
}

impl Error for DiagnosticRenderError {}

#[cfg(test)]
mod tests {
    use interloko_compiler::diagnostic::{DiagnosticArg, DiagnosticCode};
    use interloko_compiler::syntax::Span;

    use super::*;

    #[test]
    fn english_catalog_covers_all_diagnostic_codes() {
        let catalog = DiagnosticCatalog::english().expect("english catalog compiles");

        for code in DiagnosticCode::ALL {
            assert!(
                catalog.contains(*code),
                "english catalog should contain {}",
                code.as_str()
            );
        }
    }

    #[test]
    fn pseudo_catalog_covers_all_diagnostic_codes() {
        let catalog = DiagnosticCatalog::pseudo().expect("pseudo catalog compiles");

        for code in DiagnosticCode::ALL {
            assert!(
                catalog.contains(*code),
                "pseudo catalog should contain {}",
                code.as_str()
            );
        }
    }

    #[test]
    fn renders_from_code_and_args_not_fallback_text() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "pseudo",
            r#"
[messages]
"sem.unresolved-local" = "PSEUDO local={ $local }"
"#,
        )
        .expect("pseudo catalog compiles");
        let mut renderer = catalog.renderer().unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 7), DiagnosticCode::UnresolvedLocal)
            .with_arg(DiagnosticArg::text("local", "missing"));

        assert_eq!(
            renderer.render(&diagnostic).expect("diagnostic renders"),
            "PSEUDO local=missing"
        );
    }

    #[test]
    fn missing_catalog_entry_fails_loudly() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "partial",
            r#"
[messages]
"sem.unresolved-class" = "class { $class }"
"#,
        )
        .expect("partial catalog compiles");
        let mut renderer = catalog.renderer().unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 7), DiagnosticCode::UnresolvedLocal)
            .with_arg(DiagnosticArg::text("local", "missing"));

        assert_eq!(
            renderer.render(&diagnostic),
            Err(DiagnosticRenderError::MissingCatalogEntry {
                code: DiagnosticCode::UnresolvedLocal,
            })
        );
    }

    #[test]
    fn missing_required_argument_fails_loudly() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "missing-arg",
            r#"
[messages]
"sem.unresolved-local" = "local={ $local }"
"#,
        )
        .expect("catalog compiles");
        let mut renderer = catalog.renderer().unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 7), DiagnosticCode::UnresolvedLocal);

        assert_eq!(
            renderer.render(&diagnostic),
            Err(DiagnosticRenderError::MissingArgument {
                code: DiagnosticCode::UnresolvedLocal,
                name: "local".into(),
            })
        );
        let complete = diagnostic.with_arg(DiagnosticArg::text("local", "found"));
        assert_eq!(renderer.render(&complete).unwrap(), "local=found");
    }

    #[test]
    fn overrides_can_format_numeric_arguments() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "numbers",
            r#"
[messages]
"lower.invalid-semantic" = "{ $count :number minimumFractionDigits=2 }"
"#,
        )
        .unwrap();
        let mut renderer = catalog.renderer().unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 7), DiagnosticCode::LowerInvalidSemantic)
            .with_arg(DiagnosticArg::unsigned("count", 3))
            .with_arg(DiagnosticArg::text("unused", "extra"));
        assert_eq!(renderer.render(&diagnostic).unwrap(), "3.00");
    }

    #[test]
    fn converts_all_diagnostic_arg_value_shapes() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "args",
            r#"
[messages]
"lower.invalid-semantic" = "{ $artifact } { $delta } { $count } { $huge }"
"#,
        )
        .expect("arg catalog compiles");
        let mut renderer = catalog.renderer().unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 7), DiagnosticCode::LowerInvalidSemantic)
            .with_arg(DiagnosticArg::id("artifact", "art1"))
            .with_arg(DiagnosticArg::number("delta", -1))
            .with_arg(DiagnosticArg::unsigned("count", 2))
            .with_arg(DiagnosticArg::unsigned("huge", u64::MAX));

        assert_eq!(
            renderer.render(&diagnostic).expect("diagnostic renders"),
            "art1 -1 2 18446744073709551615"
        );
    }

    #[test]
    fn uncategorized_diagnostics_render_through_catalog() {
        let catalog = DiagnosticCatalog::english().unwrap();
        let mut renderer = catalog.renderer().unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 7), DiagnosticCode::Uncategorized);

        assert_eq!(
            renderer.render(&diagnostic).expect("diagnostic renders"),
            "uncategorized diagnostic"
        );
    }

    #[test]
    fn internal_compiler_errors_render_their_detail() {
        let lowering = interloko_compiler::lower::LowerError::InvalidSemantic {
            message: "if condition is not bool".into(),
            span: None,
        }
        .diagnostic()
        .expect("an internal lowering failure is reported");
        let emission = interloko_compiler::tape::TapeError::Build {
            message: "verifier rejected f0".into(),
        }
        .diagnostic()
        .expect("an internal emission failure is reported");

        let catalog = DiagnosticCatalog::english().unwrap();
        let mut english = catalog.renderer().unwrap();
        assert_eq!(
            english.render(&lowering).expect("diagnostic renders"),
            "internal compiler error: lowering rejected a checked program: if condition is not bool"
        );
        assert_eq!(
            english.render(&emission).expect("diagnostic renders"),
            "internal compiler error: execution tape builder rejected the emitted program: verifier rejected f0"
        );
        let catalog = DiagnosticCatalog::pseudo().unwrap();
        let mut pseudo = catalog.renderer().unwrap();
        for diagnostic in [&lowering, &emission] {
            assert!(
                pseudo
                    .render(diagnostic)
                    .expect("diagnostic renders")
                    .starts_with("[ps] compiler bug:")
            );
        }
    }
}
