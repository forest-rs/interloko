//! Diagnostic presentation adapters for Interloko tools.
//!
//! `interloko_compiler` emits structured diagnostic facts. This crate owns the
//! presentation step that turns those facts into user-facing text through
//! MessageFormat catalogs. The default `toml` feature supports compiling override
//! catalogs at runtime. Disable it to use only the embedded catalogs.

use std::error::Error;
use std::fmt;

use interloko_compiler::diagnostic::{
    Diagnostic, DiagnosticArg, DiagnosticArgValue, DiagnosticCode, DiagnosticMessage,
};
use message_format::runtime::{FormatError, Value};
use message_format::{Catalog, MessageFormatter};

#[cfg(feature = "toml")]
mod resource;
mod runtime;

/// Built-in English diagnostic catalog source.
pub const ENGLISH_CATALOG_TOML: &str = include_str!("../diagnostics/en.mf2.toml");

/// Built-in pseudo-localized diagnostic catalog source.
pub const PSEUDO_CATALOG_TOML: &str = include_str!("../diagnostics/pseudo.mf2.toml");

/// A compiled MessageFormat diagnostic catalog.
#[derive(Clone, Debug)]
pub struct DiagnosticCatalog {
    catalog: Catalog,
    format_locale: message_format::Locale,
}

impl DiagnosticCatalog {
    /// Loads the embedded English diagnostic catalog.
    pub fn english() -> Result<Self, DiagnosticCatalogError> {
        Self::embedded(include_bytes!(concat!(env!("OUT_DIR"), "/en.mfcat")))
    }

    /// Loads the embedded pseudo-localized diagnostic catalog.
    pub fn pseudo() -> Result<Self, DiagnosticCatalogError> {
        Self::embedded(include_bytes!(concat!(env!("OUT_DIR"), "/pseudo.mfcat")))
    }

    fn embedded(bytes: &'static [u8]) -> Result<Self, DiagnosticCatalogError> {
        let catalog = Catalog::from_static(bytes)
            .map_err(|error| DiagnosticCatalogError::Load(error.to_string()))?;
        Ok(Self {
            catalog,
            format_locale: "en".parse().expect("valid English locale"),
        })
    }

    /// Loads the catalog selected by the Interloko command-line environment.
    ///
    /// `INTERLOKO_DIAGNOSTIC_CATALOG` specifies a TOML file and takes precedence
    /// over `INTERLOKO_DIAGNOSTIC_LOCALE` (`en` by default, or `pseudo`).
    /// `INTERLOKO_DIAGNOSTIC_FORMAT_LOCALE` separately selects ICU formatting
    /// rules (English by default), regardless of which catalog is selected.
    /// An invalid selection is an error, with no fallback to another catalog.
    #[cfg(feature = "toml")]
    pub fn from_env() -> Result<Self, DiagnosticCatalogError> {
        use std::{env, fs, path::PathBuf};

        let mut catalog = if let Some(path) = env::var_os("INTERLOKO_DIAGNOSTIC_CATALOG") {
            let path = PathBuf::from(path);
            let source = fs::read_to_string(&path).map_err(|error| {
                DiagnosticCatalogError::Read(format!("{}: {error}", path.display()))
            })?;
            Self::from_toml_source(path.display().to_string(), &source)?
        } else {
            let locale = env::var_os("INTERLOKO_DIAGNOSTIC_LOCALE").unwrap_or_else(|| "en".into());
            match locale.to_str() {
                Some("en") => Self::english(),
                Some("pseudo") => Self::pseudo(),
                _ => Err(DiagnosticCatalogError::UnsupportedLocale(
                    locale.to_string_lossy().into_owned(),
                )),
            }?
        };
        if let Some(locale) = env::var_os("INTERLOKO_DIAGNOSTIC_FORMAT_LOCALE") {
            catalog.format_locale = parse_format_locale(&locale.to_string_lossy())?;
        }
        Ok(catalog)
    }

    /// Compiles a diagnostic catalog from a MessageFormat resource TOML source.
    ///
    /// Primary IDs match [`DiagnosticCode::as_str`]. Include the auxiliary
    /// entries referenced by labels, notes and structured argument values.
    #[cfg(feature = "toml")]
    pub fn from_toml_source(
        name: impl Into<String>,
        source: &str,
    ) -> Result<Self, DiagnosticCatalogError> {
        let name = name.into();
        let input = message_format_resource_toml::parse_resource_toml(&name, source)
            .map_err(|err| DiagnosticCatalogError::ResourceToml(format!("{name}: {err}")))?;
        let bytes = resource::builder(input)
            .and_then(|builder| builder.compile_bytes())
            .map_err(|error| DiagnosticCatalogError::Compile(error.to_string()))?;
        let catalog = Catalog::from_vec(bytes)
            .map_err(|error| DiagnosticCatalogError::Load(error.to_string()))?;
        Ok(Self {
            catalog,
            format_locale: "en".parse().expect("valid English locale"),
        })
    }

    /// Returns true when this catalog contains a message for `code`.
    #[must_use]
    pub fn contains(&self, code: DiagnosticCode) -> bool {
        self.catalog.resolve(code.as_str()).is_ok()
    }

    /// Creates a reusable formatter borrowing this catalog.
    ///
    /// Uses English number and plural rules unless the CLI environment
    /// explicitly selected another formatting locale.
    pub fn renderer(&self) -> Result<DiagnosticRenderer<'_>, DiagnosticCatalogError> {
        self.renderer_for_parsed_locale(&self.format_locale)
    }

    /// Creates a reusable formatter using the supplied ICU formatting locale.
    pub fn renderer_for_locale(
        &self,
        locale: &str,
    ) -> Result<DiagnosticRenderer<'_>, DiagnosticCatalogError> {
        self.renderer_for_parsed_locale(&parse_format_locale(locale)?)
    }

    fn renderer_for_parsed_locale(
        &self,
        locale: &message_format::Locale,
    ) -> Result<DiagnosticRenderer<'_>, DiagnosticCatalogError> {
        let formatter = self
            .catalog
            .formatter_for_locale(locale)
            .map_err(|error| DiagnosticCatalogError::Formatter(error.to_string()))?;
        Ok(DiagnosticRenderer { formatter })
    }
}

fn parse_format_locale(locale: &str) -> Result<message_format::Locale, DiagnosticCatalogError> {
    locale.parse::<message_format::Locale>().map_err(|error| {
        DiagnosticCatalogError::InvalidFormatLocale {
            locale: locale.to_owned(),
            message: error.to_string(),
        }
    })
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
        self.format_message(diagnostic.code, &diagnostic.args)
    }

    fn format_message(
        &mut self,
        code: DiagnosticCode,
        args: &[DiagnosticArg],
    ) -> Result<String, DiagnosticRenderError> {
        let values = self.values(args)?;
        self.formatter
            .format_named_strict(code.as_str(), values)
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

    /// Renders a note, label or other message using the same catalog and locale.
    pub fn render_message(
        &mut self,
        message: &DiagnosticMessage,
    ) -> Result<String, DiagnosticRenderError> {
        let values = self.values(&message.args)?;
        self.formatter
            .format_named_strict(message.id, values)
            .map_err(|error| DiagnosticRenderError::Message {
                id: message.id,
                message: error.to_string(),
            })
    }

    fn values<'a>(
        &mut self,
        args: &'a [DiagnosticArg],
    ) -> Result<Vec<(&'a str, Value<'a>)>, DiagnosticRenderError> {
        args.iter()
            .map(|arg| Ok((arg.name.as_str(), self.value(&arg.value)?)))
            .collect()
    }

    fn value<'a>(
        &mut self,
        value: &'a DiagnosticArgValue,
    ) -> Result<Value<'a>, DiagnosticRenderError> {
        Ok(match value {
            DiagnosticArgValue::Text(value) | DiagnosticArgValue::Id(value) => {
                value.as_str().into()
            }
            DiagnosticArgValue::Number(value) => (*value).into(),
            // MF2 integers are signed. Preserve larger offsets as exact decimal text.
            DiagnosticArgValue::Unsigned(value) => i64::try_from(*value)
                .map(Value::Int)
                .unwrap_or_else(|_| value.to_string().into()),
            DiagnosticArgValue::Message(message) => self.render_message(message)?.into(),
            DiagnosticArgValue::Alternatives(values) => {
                let Some((first, rest)) = values.split_first() else {
                    return Ok("".into());
                };
                let mut left = self.value(first)?;
                for alternative in rest {
                    let right = self.value(alternative)?;
                    left = self
                        .formatter
                        .format_named_strict("list.or", [("left", left), ("right", right)])
                        .map_err(|error| DiagnosticRenderError::Message {
                            id: "list.or",
                            message: error.to_string(),
                        })?
                        .into();
                }
                left
            }
        })
    }
}

/// Error returned when loading or initializing a diagnostic catalog fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticCatalogError {
    /// The requested built-in locale does not exist.
    UnsupportedLocale(String),
    /// The selected override file could not be read as UTF-8.
    Read(String),
    /// The resource TOML adapter rejected the catalog source.
    ResourceToml(String),
    /// MessageFormat compilation rejected the catalog source.
    Compile(String),
    /// MessageFormat rejected the compiled catalog bytes.
    Load(String),
    /// The formatter could not initialize its locale data.
    Formatter(String),
    /// The requested MessageFormat formatting locale is malformed or unsupported.
    InvalidFormatLocale {
        /// Locale identifier supplied by the caller.
        locale: String,
        /// Locale parser's explanation.
        message: String,
    },
}

impl fmt::Display for DiagnosticCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedLocale(locale) => {
                write!(formatter, "unsupported diagnostic locale `{locale}`")
            }
            Self::Read(message) => write!(formatter, "failed to read {message}"),
            Self::ResourceToml(message) => {
                write!(formatter, "diagnostic catalog resource error: {message}")
            }
            Self::Load(message) => write!(formatter, "diagnostic catalog load error: {message}"),
            Self::Formatter(message) => write!(formatter, "diagnostic formatter error: {message}"),
            Self::InvalidFormatLocale { locale, message } => {
                write!(
                    formatter,
                    "invalid diagnostic format locale `{locale}`: {message}"
                )
            }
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
    /// Rendering an auxiliary catalog entry failed.
    Message {
        /// Stable catalog entry ID.
        id: &'static str,
        /// MessageFormat error description.
        message: String,
    },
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
            Self::Message { id, message } => {
                write!(formatter, "failed to format `{id}`: {message}")
            }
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
        let catalog = DiagnosticCatalog::english().expect("english catalog loads");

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
        let catalog = DiagnosticCatalog::pseudo().expect("pseudo catalog loads");

        for code in DiagnosticCode::ALL {
            assert!(
                catalog.contains(*code),
                "pseudo catalog should contain {}",
                code.as_str()
            );
        }
    }

    #[test]
    fn apply_target_uses_the_compilers_expected_type_in_both_catalogs() {
        let diagnostic =
            Diagnostic::error(Span::new(0, 1), DiagnosticCode::ApplyTargetTypeMismatch)
                .with_arg(DiagnosticArg::text("expected", "<callable>"))
                .with_arg(DiagnosticArg::text("actual", "<integer>"));
        for (catalog, expected) in [
            (
                DiagnosticCatalog::english().unwrap(),
                "apply calls a function, generic or <callable> value, not <integer>",
            ),
            (
                DiagnosticCatalog::pseudo().unwrap(),
                "[ps] apply target got <integer>, need <callable>",
            ),
        ] {
            assert_eq!(
                catalog.renderer().unwrap().render(&diagnostic).unwrap(),
                expected
            );
        }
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

    #[test]
    #[cfg(feature = "toml")]
    fn formatting_locale_is_independent_from_catalog_language() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "number",
            r#"[messages]
"lower.invalid-semantic" = "{ $count :number }"
"#,
        )
        .unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 1), DiagnosticCode::LowerInvalidSemantic)
            .with_arg(DiagnosticArg::unsigned("count", 1234));
        assert_eq!(
            catalog.renderer().unwrap().render(&diagnostic).unwrap(),
            "1,234"
        );
        assert_eq!(
            catalog
                .renderer_for_locale("fr")
                .unwrap()
                .render(&diagnostic)
                .unwrap(),
            "1\u{202f}234"
        );
        assert!(matches!(
            catalog.renderer_for_locale("not a locale"),
            Err(DiagnosticCatalogError::InvalidFormatLocale { .. })
        ));
    }
}

#[cfg(all(test, feature = "toml"))]
mod override_tests {
    use interloko_compiler::diagnostic::DiagnosticArg;
    use interloko_compiler::syntax::Span;

    use super::*;

    #[test]
    fn nested_messages_and_alternatives_use_the_same_catalog() {
        let source = r#"[messages]
"syntax.expected-token" = "attendu { $expected }"
"grammar.expected-name" = "un nom"
"list.or" = "{ $left } ou { $right }"
"#;
        let catalog = DiagnosticCatalog::from_toml_source("custom", source).unwrap();
        let diagnostic = Diagnostic::error(Span::new(0, 0), DiagnosticCode::SyntaxExpectedToken)
            .with_arg(DiagnosticArg::new(
                "expected",
                DiagnosticArgValue::Alternatives(vec![
                    DiagnosticArgValue::Message(DiagnosticMessage::new("grammar.expected-name")),
                    DiagnosticArgValue::Text("`class`".into()),
                    DiagnosticArgValue::Text("`end`".into()),
                ]),
            ));
        assert_eq!(
            catalog.renderer().unwrap().render(&diagnostic).unwrap(),
            "attendu un nom ou `class` ou `end`"
        );
        let incomplete = DiagnosticCatalog::from_toml_source(
            "missing",
            source.split("\n\"list.or").next().unwrap(),
        )
        .unwrap();
        assert!(matches!(
            incomplete.renderer().unwrap().render(&diagnostic),
            Err(DiagnosticRenderError::Message { id: "list.or", .. })
        ));
    }

    #[test]
    fn invalid_overrides_identify_the_source_and_message() {
        let resource = DiagnosticCatalog::from_toml_source("bad.toml", "[messages").unwrap_err();
        assert!(
            matches!(resource, DiagnosticCatalogError::ResourceToml(ref detail) if detail.contains("bad.toml"))
        );
        let message = DiagnosticCatalog::from_toml_source(
            "broken.toml",
            r#"
[messages]
"sem.unresolved-local" = "local {"
"#,
        )
        .unwrap_err();
        assert!(
            matches!(message, DiagnosticCatalogError::Compile(ref detail)
            if detail.contains("broken.toml") && detail.contains("sem.unresolved-local")),
            "{message}"
        );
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
}
