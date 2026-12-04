//! Oxc → ESTree JSON → typed IR → Rust text.
//!
//! This module is intentionally private: the stable surface is [`crate::generate`], [`crate::config`],
//! and [`crate::prelude`]. What lives here:
//!
//! - **Lexer** ([`lexer`]) — parse TS to a [`serde_json::Value`] ESTree tree.
//! - **Parser** ([`parser`]) — interpret Convex `defineSchema` / `defineTable` / `v.*` and exported
//!   `query`/`mutation`/`action` shapes into [`ir`].
//! - **Function spec** ([`spec`]) — validate committed `convex function-spec` JSON and lower it to
//!   the same function IR.
//! - **Source-neutral IR** ([`ir`]) — typed validators, canonical function identity, metadata,
//!   optional field presence, and source provenance shared by adapters and codegen.
//! - **Validator model** ([`validator`]) — typed `v.*` tree used by the source-neutral IR.
//! - **Codegen** ([`codegen`]) — stringify that model as a Rust source artifact.
//! - **AST spike** ([`ast`]) — direct Oxc `Program` walks; not used by [`crate::generate`] yet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::Value as JsonValue;

use crate::convex::lexer::generate_javascript_ast;
use crate::error::ConvexTypeGeneratorError;

#[allow(dead_code)]
pub(crate) mod ast;
pub(crate) mod codegen;
pub(crate) mod ir;
pub(crate) mod lexer;
pub(crate) mod parser;
pub(crate) mod spec;
pub(crate) mod utils;
pub(crate) mod validator;

/// Parse `schema.ts` through Oxc; returns the ESTree program as JSON ([`lexer::generate_javascript_ast`]).
#[cfg(test)]
pub(crate) fn create_schema_ast(path: &Path) -> Result<JsonValue, ConvexTypeGeneratorError>
{
    // Validate path exists before processing
    if !path.exists() {
        return Err(ConvexTypeGeneratorError::MissingSchemaFile { path: path.into() });
    }

    generate_javascript_ast(path)
}

/// Parse every function source path; keys are **canonical** path strings (UTF-8 lossy).
///
/// [`BTreeMap`] keeps iteration order deterministic for stable codegen. Basenames alone would collide
/// for `convex/a/foo.ts` vs `convex/b/foo.ts`; full canonical keys keep ASTs separate while
/// [`parser::parse_function_ast`] resolves root-relative module identity.
pub(crate) fn create_function_asts(paths: Vec<PathBuf>) -> Result<BTreeMap<String, JsonValue>, ConvexTypeGeneratorError>
{
    let mut function_asts = BTreeMap::new();
    let mut pending = paths;
    // If worker threads cannot start, parse on the calling thread instead.
    let pool = rayon::ThreadPoolBuilder::new()
        .stack_size(PARSE_STACK_BYTES)
        .thread_name(|index| format!("convex-typegen-parse-{index}"))
        .build()
        .ok();
    // Parse breadth-first in waves: every file in a wave is independent, so Oxc parsing and ESTree
    // conversion run in parallel. Results merge into the ordered map, so output stays deterministic.
    while !pending.is_empty() {
        let mut wave = BTreeMap::new();
        for path in pending.drain(..) {
            let canonical = path.canonicalize().map_err(|error| ConvexTypeGeneratorError::Io {
                file: path.clone(),
                error,
            })?;
            let key = canonical.to_string_lossy().to_string();
            canonical
                .file_name()
                .ok_or_else(|| ConvexTypeGeneratorError::InvalidPath(key.clone()))?
                .to_str()
                .ok_or_else(|| ConvexTypeGeneratorError::InvalidUnicode(key.clone()))?;
            if !function_asts.contains_key(&key) {
                wave.entry(key).or_insert(canonical);
            }
        }
        let parse = |(key, canonical): (String, PathBuf)| {
            let mut ast = generate_javascript_ast(&canonical)?;
            prune_function_bodies(&mut ast);
            let imports = relative_imports(&canonical, &ast);
            Ok((key, ast, imports))
        };
        let parsed: Vec<Result<_, ConvexTypeGeneratorError>> = match &pool {
            Some(pool) => pool.install(|| wave.into_par_iter().map(parse).collect()),
            None => wave.into_iter().map(parse).collect(),
        };
        // Report the first failure in path order regardless of thread scheduling.
        for result in parsed {
            let (key, ast, imports) = result?;
            pending.extend(imports);
            function_asts.insert(key, ast);
        }
    }

    Ok(function_asts)
}

/// Stack size for parse workers, matching a typical main thread.
///
/// Oxc parsing and ESTree (de)serialization recurse with nesting depth. Rayon's default 2 MiB
/// worker stacks overflow (aborting the process) on deeply nested sources that the main thread
/// rejects with an ordinary error, so the workers get the main thread's budget instead.
const PARSE_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Drop the bodies of function expressions and declarations.
///
/// Lowering reads only module-level bindings and validator call arguments, never statements
/// inside a function (for example a `handler`). Dropping those subtrees right after parsing
/// keeps them out of the ASTs retained for the whole project (#91).
fn prune_function_bodies(node: &mut JsonValue)
{
    match node {
        JsonValue::Array(values) => values.iter_mut().for_each(prune_function_bodies),
        JsonValue::Object(values) => {
            if matches!(
                values.get("type").and_then(JsonValue::as_str),
                Some("ArrowFunctionExpression" | "FunctionExpression" | "FunctionDeclaration")
            ) && let Some(body) = values.get_mut("body")
            {
                *body = JsonValue::Null;
            }
            values.values_mut().for_each(prune_function_bodies);
        }
        _ => {}
    }
}

/// Existing files named by the module's relative `import` declarations.
fn relative_imports(canonical: &Path, ast: &JsonValue) -> Vec<PathBuf>
{
    let mut imports = Vec::new();
    for declaration in ast["body"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| node["type"] == "ImportDeclaration")
    {
        let Some(specifier) = declaration["source"]["value"].as_str().filter(|value| value.starts_with('.')) else {
            continue;
        };
        let base = canonical.parent().unwrap_or(Path::new(".")).join(specifier);
        let mut candidates = vec![base.clone()];
        if base.extension().is_none() {
            candidates.extend([
                base.with_extension("ts"),
                base.with_extension("tsx"),
                base.with_extension("js"),
                base.with_extension("jsx"),
                base.join("index.ts"),
            ]);
        }
        if let Some(found) = candidates.into_iter().find(|candidate| candidate.is_file()) {
            imports.push(found);
        }
    }
    imports
}

#[cfg(test)]
mod create_schema_ast_tests
{
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::create_schema_ast;

    #[test]
    fn errors_when_path_does_not_exist()
    {
        let p = PathBuf::from("/nonexistent/convex-typegen/schema-xyz.ts");
        assert!(matches!(
            create_schema_ast(&p).unwrap_err(),
            crate::error::ConvexTypeGeneratorError::MissingSchemaFile { path } if path == p
        ));
    }

    #[test]
    fn parses_valid_typescript_file()
    {
        let tmp = tempdir().unwrap();
        let p = tmp.path().join("f.ts");
        fs::write(&p, "export const x: number = 1;\n").unwrap();
        let ast = create_schema_ast(&p).unwrap();
        assert!(ast["body"].as_array().is_some());
    }

    #[test]
    fn empty_file_yields_empty_schema_file_error()
    {
        let tmp = tempdir().unwrap();
        let p = tmp.path().join("empty.ts");
        fs::write(&p, "   \n\t  ").unwrap();
        assert!(matches!(
            create_schema_ast(&p).unwrap_err(),
            crate::error::ConvexTypeGeneratorError::EmptySchemaFile { .. }
        ));
    }
}

#[cfg(test)]
mod create_function_asts_tests
{
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::create_function_asts;

    #[test]
    fn empty_paths_yields_empty_map()
    {
        let m = create_function_asts(vec![]).unwrap();
        assert!(m.is_empty());
    }

    #[test]
    fn canonical_keys_and_parses_each_file()
    {
        let tmp = tempdir().unwrap();
        let a = tmp.path().join("a.ts");
        fs::write(&a, "export const n = 1;\n").unwrap();
        let m = create_function_asts(vec![a]).unwrap();
        assert_eq!(m.len(), 1);
        let (_k, v) = m.iter().next().unwrap();
        assert!(v["body"].as_array().is_some());
    }

    #[test]
    fn deep_nesting_in_parallel_parse_is_an_error_not_a_stack_overflow()
    {
        let tmp = tempdir().unwrap();
        let deep = tmp.path().join("deep.ts");
        let depth = 3_000;
        fs::write(
            &deep,
            format!("export const d = {}1{};\n", "(".repeat(depth), ")".repeat(depth)),
        )
        .unwrap();
        let other = tmp.path().join("other.ts");
        fs::write(&other, "export const n = 1;\n").unwrap();
        // Two files in one wave puts at least one parse on a worker thread.
        let result = create_function_asts(vec![deep, other]);
        assert!(
            matches!(
                result,
                Ok(_) | Err(crate::error::ConvexTypeGeneratorError::SerializationFailed(_))
            ),
            "{result:?}"
        );
    }

    #[test]
    fn errors_on_nonexistent_path()
    {
        let p = PathBuf::from("/nonexistent/convex-typegen/missing.ts");
        let err = create_function_asts(vec![p]).unwrap_err();
        assert!(matches!(err, crate::error::ConvexTypeGeneratorError::Io { .. }));
    }
}
