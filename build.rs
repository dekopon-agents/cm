//! Generates the HTTP client from the vendored OpenAPI document, so a route `cm` and the
//! API disagree on does not compile.
//!
//! progenitor takes one success type and one error type per operation, and counts a
//! `default` response as both. Every operation in the document answers `200` with its
//! type and `default` with `Problem`, so `default` is read as `4XX` and `5XX` here: the
//! same responses, in the form progenitor takes.

use std::error::Error;
use std::path::PathBuf;

use serde_json::Value;

const DOCUMENT: &str = "openapi/cm-api.json";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed={DOCUMENT}");
    let mut document: Value = serde_json::from_str(&std::fs::read_to_string(DOCUMENT)?)?;
    let paths = document["paths"].as_object_mut().ok_or("no paths")?;
    for operation in paths.values_mut().filter_map(Value::as_object_mut) {
        for operation in operation.values_mut() {
            let responses = operation["responses"]
                .as_object_mut()
                .ok_or("no responses")?;
            let problem = responses
                .remove("default")
                .ok_or("an operation has no default")?;
            responses.insert("4XX".to_owned(), problem.clone());
            responses.insert("5XX".to_owned(), problem);
        }
    }
    let spec: openapiv3::OpenAPI = serde_json::from_value(document)?;
    // Log route templates from the spec, never URLs containing request parameters.
    let mut routes =
        String::from("fn route(operation: &str) -> &'static str { match operation {\n");
    for (path, _, operation) in spec.operations() {
        if let Some(id) = &operation.operation_id {
            use std::fmt::Write;
            writeln!(routes, "{id:?} => {path:?},")?;
        }
    }
    routes.push_str("_ => \"unknown\", } }\n");
    let mut settings = progenitor::GenerationSettings::default();
    settings.with_interface(progenitor::InterfaceStyle::Positional);
    settings.with_patch(
        "RecipeKind",
        progenitor::TypePatch::default().with_derive("clap::ValueEnum"),
    );
    let generator = progenitor::Generator::build(&settings, &spec)?;
    let code = prettyplease::unparse(&syn::parse2(generator.generate_sdk().into_stream())?);
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(out.join("api.rs"), code)?;
    std::fs::write(out.join("routes.rs"), routes)?;
    Ok(())
}
