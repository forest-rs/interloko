//! Compile the bundled diagnostic catalogs and check translation inputs.

use std::{env, error::Error, fs, path::PathBuf, process::ExitCode};

use message_format::compiler::CatalogBuilder;
use message_format_resource_toml::parse_resource_toml;

#[path = "src/resource.rs"]
mod resource;

fn read_catalog(locale: &str) -> Result<CatalogBuilder, Box<dyn Error>> {
    let path = format!("diagnostics/{locale}.mf2.toml");
    println!("cargo::rerun-if-changed={path}");
    let source = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
    let input = parse_resource_toml(&path, &source).map_err(|error| format!("{path}: {error}"))?;
    Ok(resource::builder(input)?)
}

fn main() -> ExitCode {
    if let Err(error) = compile_catalogs() {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn compile_catalogs() -> Result<(), Box<dyn Error>> {
    let english = read_catalog("en")?;
    let pseudo = read_catalog("pseudo")?;
    let issues = pseudo.unexpected_arguments(&english);
    if !issues.is_empty() {
        for issue in issues {
            eprintln!("{issue}");
        }
        return Err("pseudo diagnostics require arguments absent from English".into());
    }

    let out = PathBuf::from(env::var("OUT_DIR")?);
    fs::write(out.join("en.mfcat"), english.compile_bytes()?)?;
    fs::write(out.join("pseudo.mfcat"), pseudo.compile_bytes()?)?;
    Ok(())
}
